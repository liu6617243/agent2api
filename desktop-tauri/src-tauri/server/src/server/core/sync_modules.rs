//! 各模块的 WebDAV 同步通道（技能仓库 / 用量统计 / 号池管家）。
//!
//! ```text
//! GET  /api/sync-modules               四个模块的目录 + 各自上次同步的结论
//! PUT  /api/sync-modules/roots         保存目录名（部分更新）
//! POST /api/sync-modules/roots/reset   某个目录恢复默认
//! POST /api/sync-modules/run           { id } 立即同步一个模块
//! ```
//!
//! ── 三种数据形态，两条通道 ────────────────────────────────────
//!   · **目录树**（技能仓库）→ 与记忆同一套「整包 + 三方合并」：每台设备传一个
//!     `<device>.tar.gz`，包里带 manifest.json（路径 → hash/size），接收端拿
//!     base / local / remote 三份清单逐路径判定；
//!   · **SQLite 表**（用量统计 / 号池管家）→ 单份 `snapshot.json`，最后同步的那台
//!     为准（与设置页「云同步」同取向）。逐行仲裁在这里没有意义：用量是按天的
//!     聚合、号池是账号列表，两边都改同一行时本来就只有「谁的更新」这一个答案；
//!   · **记忆中枢** → 不在这里。它有自己的引擎（`core::memory::sync`）、自己的
//!     冲突队列与裁决界面，本模块只借用它的目录名（见 `sync_roots`）。
//!
//! ── 技能仓库为什么不做人工裁决 ────────────────────────────────
//! 记忆是「只有用户自己能重建」的数据，所以冲突必须停下来问人。技能仓库是
//! **文件集合**（每个技能一个目录），同一路径两边都改（同一个 SKILL.md）在
//! 现实里几乎只发生在「刚收纳完就在另一台机器上编辑」这一种场景，而它的正确
//! 答案通常是「以刚编辑的那台为准」。所以这里的口径是：**冲突保留本机、计数
//! 上报、该路径不推进基线** —— 下一轮仍会报同一条（可见、不静默），用户在哪台
//! 机器上编辑就以哪台为准。代价是这一条不会自己收敛，好处是它永远不会静默
//! 丢掉本机刚写的东西。
//!
//! ── 表类模块为什么要比内容哈希 ────────────────────────────────
//! 「拉下来 → 立刻推回去」会每次给文件换一个新 `exportedAt`，另一台机器于是
//! 永远看到「远端比我新」→ 又拉又推，两台机器之间无限打乒乓。所以上传前先比
//! 内容哈希（不含 `exportedAt` 的那部分）：内容一样就不传，只推进「已应用到
//! 哪个时刻」。这样两边收敛到同一个哈希之后，同步就变成零传输。
//!
//! ── 为什么账号凭证跨设备可能解不开 ────────────────────────────
//! `accounts.data` 在库里是 `enc1:` 信封，密钥是本机的 `account.key`。号池模块
//! 原样搬运密文（不解密、不重加密），所以**两台设备的 `account.key` 不同时，
//! 导过去的账号解不开**。这是「不经同步密码就直接传账号」的固有代价，也正是
//! 设置页云同步要用同步密码封装 `account.key.enc` 的原因。这里不偷偷把密钥传上
//! 网盘：WebDAV 凭据不等于同步密码，明文密钥落第三方存储等于把所有账号交出去。
//! 需要真正换机接管账号时走「设置 → 数据 → 云同步」的导入密钥流程。

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tar::{Archive, Builder, Header};

use crate::server::access;
use crate::server::core::cloud_sync::sha256_hex;
use crate::server::core::cloud_sync::webdav::{self, block_on};
use crate::server::core::crypto;
use crate::server::core::memory;
use crate::server::core::memory::index;
use crate::server::core::{skills_hub, sync_roots};
use crate::server::db::Db;
use crate::server::logging;

/// 各模块的同步状态与基线（kv 保留键，见 `db::schema::RESERVED_KV_KEYS`）。
const STATE_KEY: &str = "syncModuleState";

/// 单个模块的包体上限。技能仓库是纯文本 + 少量图片，50MB 已经非常宽松；
/// 超过它更可能是「把某个大目录当技能收进来了」，值得报错而不是硬传。
const MAX_PACK_BYTES: usize = 50 * 1024 * 1024;

/// 表快照的上限。用量按天聚合、号池是账号列表，正常都在几百 KB 量级。
const MAX_TABLE_BYTES: usize = 64 * 1024 * 1024;

// 本模块里几十处 `block_on(...)` 用的是 `cloud_sync::webdav::block_on`（模块顶部
// 已 `use`）。判据与实现都在那边 —— 记忆同步现在也要调同一个
// `ensure_remote_directories`，第三份复制没有意义。

// ── 状态 ─────────────────────────────────────────────────────

fn load_state() -> Map<String, Value> {
    let raw = access::kv_get(STATE_KEY).unwrap_or_default();
    serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn save_state(state: &Map<String, Value>) {
    if let Ok(text) = serde_json::to_string(state) {
        access::kv_put(STATE_KEY, &text);
    }
}

fn state_of(id: &str) -> Map<String, Value> {
    load_state()
        .remove(id)
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

/// 把某个模块的状态合并进整份状态。
///
/// 读-改-写：同步入口只有「立即同步」按钮与页面重载，两者都在 HTTP handler 里
/// 串行执行，不存在两个模块同时写这一行的窗口。
fn merge_state(id: &str, patch: Map<String, Value>) {
    let mut state = load_state();
    let mut current = state
        .remove(id)
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    for (key, value) in patch {
        current.insert(key, value);
    }
    state.insert(id.to_string(), Value::Object(current));
    save_state(&state);
}

// ── 对外：页面数据 ───────────────────────────────────────────

/// 四个模块的目录 + 各自上次同步的结论。
///
/// ── 为什么记忆中枢的状态要在这里补齐（2026-11-29）────────────
/// 记忆的同步状态本来就存在 `core::memory::sync` 自己的 kv 里（`LAST_KEY` /
/// `LAST_RESULT_KEY`），不在 `syncModuleState`。早先的做法是前端把记忆那一行
/// **手写**在最前面，于是「四个模块」在代码里是「一个特例 + 三个循环」。
///
/// 那个写法有两个代价，都在对齐 AgentHub 时暴露出来：
///   · 顺序不能由 `sync_roots::MODULES` 一处决定 —— 想让记忆排在最后得改前端；
///   · 记忆那一行的「已就绪 / 上次同步」字段来源与另外三行不同（`data.configured`
///     vs `state.lastAt`），任何一次字段改名都要改两处，漏一处就是那一行静默变空。
///
/// 所以这里把记忆的状态**翻译成同一种形状**（`lastAt` / `lastError`），前端就
/// 只剩一个循环。注意只翻译、不复制：取值仍来自 `memory::sync`，本模块不写它
/// 的 kv —— 两套引擎各自维护自己的基线，这里只是把读数摊平给页面。
fn memory_state() -> Value {
    // 只读 kv，不转调 `memory::sync::status()` —— 那个会全量扫记忆目录，
    // 而本函数在每次页面渲染时都会被调用（见 `last_snapshot` 的注释）。
    let (last_at, last_result) = memory::sync::last_snapshot();
    // 注意 `lastResult` 存的**不是** `Outcome::to_json()` 那个带 `status` 的信封，
    // 而是成功分支里的 `summary` 本身（见 `sync.rs` 里 `sync_set(LAST_RESULT_KEY,
    // &summary.to_string())`）。失败时它压根不会被写 —— 所以「上次失败」这件事
    // 这里读不到，不要试图从 `result.error` 里挖（挖不到，而且会误导下一个人）。
    let mut state = serde_json::Map::new();
    if last_at > 0 {
        state.insert("lastAt".to_string(), json!(last_at));
    }
    // `result` 照搬：页面要显示「下行 N / 冲突 N」这类摘要，与另外三个模块
    // 读的是同一个键。记忆的 summary 字段名（`pulled` / `conflicts` / `deleted`）
    // 与技能仓库那套一致，前端不用为它单开分支。
    if last_result.is_object() {
        state.insert("result".to_string(), last_result);
    }
    Value::Object(state)
}

pub fn overview() -> Value {
    let state = load_state();
    let modules: Vec<Value> = sync_roots::roots()
        .into_iter()
        .map(|row| {
            let id = row.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            // 记忆中枢的读数来自它自己的引擎；其余三个来自 `syncModuleState`。
            let stored = if id == "memory" {
                memory_state()
            } else {
                state.get(&id).cloned().unwrap_or_else(|| json!({}))
            };
            json!({
                "id": id,
                "label": row.get("label").cloned().unwrap_or(json!("")),
                "root": row.get("root").cloned().unwrap_or(json!("")),
                "defaultRoot": row.get("defaultRoot").cloned().unwrap_or(json!("")),
                "custom": row.get("custom").cloned().unwrap_or(json!(false)),
                // 记忆中枢由 `core::memory::sync` 自己跑；页面上它的「立即同步」
                // 走的是 `/api/memory/sync/run`，不是这里的 `/run`。
                "selfManaged": row.get("id").and_then(Value::as_str) != Some("memory"),
                "state": stored,
            })
        })
        .collect();
    json!({ "modules": modules, "ready": memory::sync::webdav_ready() })
}

/// 保存目录名（部分更新）。返回整份生效值。
pub fn save_roots(patch: &Value) -> Result<Value, String> {
    let roots = sync_roots::save(patch)?;
    Ok(json!({ "roots": roots }))
}

/// 某个目录恢复默认。
pub fn reset_root(id: &str) -> Result<Value, String> {
    let roots = sync_roots::reset(id)?;
    Ok(json!({ "roots": roots }))
}

/// 技能仓库真身目录（页面要显示「同步的是哪个目录」）。
pub fn skills_root() -> PathBuf {
    skills_hub::skills_dir()
}

// ── 对外：跑一次 ─────────────────────────────────────────────

/// 立即同步一个模块。`db` 只有表类模块需要。
///
/// ── 失败为什么也要落状态（2026-11-29）────────────────────────
/// 早先只有成功分支写 `lastAt` / `result`，失败直接 `?` 抛给 HTTP。结果是页面
/// 上那一行在失败之后**什么都不会变** —— 没有时间、没有原因，看起来跟「从没同步过」
/// 一模一样，用户会以为按钮没生效，然后反复点。
///
/// 所以这里兜一层：失败也写 `lastError`（并清掉上一次的 `result`，否则页面会
/// 同时显示「上次成功：下行 3 个」和「上次失败：401」，自相矛盾）。
pub fn run(id: &str, db: Option<&Db>) -> Result<Value, String> {
    let Some(module) = sync_roots::find(id) else {
        return Err(format!("未知模块：{id}"));
    };
    let outcome = match module.kind {
        sync_roots::ModuleKind::Memory => {
            // 记忆有自己的引擎与冲突队列，这里只转调 —— 复制一份逻辑会让两处
            // 对「基线 / 冲突 / 批量删除守卫」的口径慢慢漂开。
            //
            // 它的失败**不是** `Err`：`sync_now()` 返回 `Outcome`，失败是
            // `Outcome::Failed(msg)` 这个值。直接 `.to_json()` 交给页面，用户
            // 只会在 HTTP 200 的响应体里看到 `status: failed` —— 那一行仍然不写
            // `lastError`，也就仍然显示成「从没同步过」。所以这里把它翻成同一份
            // 状态，让四行的失败表现一致。
            let outcome = memory::sync::sync_now();
            if let Some(error) = outcome_error(&outcome) {
                record_failure(id, &error);
            }
            outcome.to_json()
        }
        sync_roots::ModuleKind::Tree => match run_tree(id, module.label) {
            Ok(value) => {
                // ── 技能仓库同步完必须清规划缓存（2026-11-29）──────────
                // `run_tree` 会往中央库（`skills_hub::skills_dir()`）写 / 删文件，
                // 而规划里的「中央未登记」（`hub_extra`）是**扫中央库磁盘目录**
                // 得出的。不清缓存的话，紧接着第 280 行的 `overview()` 会拿
                // 30 秒窗口内的旧规划 —— 刚拉下来的技能在「待处理」里看不到，
                // 用户会以为同步没生效。
                //
                // 为什么不只靠 `channel_sig()`：那个指纹现在确实也覆盖中央库了
                // （见 `plan::channel_sig` 的「中央库也要进指纹」一段），但它是
                // **被动兜底** —— 只比条目名 / mtime / 长度，靠 mtime 传递来推断
                // 「内容变了」。同步是**本进程自己**刚做完的明确事实，没有理由
                // 去猜：直接清掉，把 65 ms 的 stat 也省了。
                skills_hub::invalidate();
                value
            }
            Err(error) => {
                record_failure(id, &error);
                return Err(error);
            }
        },
        sync_roots::ModuleKind::Tables(tables) => {
            let Some(db) = db else {
                let error = "数据库不可用，无法同步这张表".to_string();
                record_failure(id, &error);
                return Err(error);
            };
            match run_tables(id, module.label, tables, db) {
                Ok(value) => value,
                Err(error) => {
                    record_failure(id, &error);
                    return Err(error);
                }
            }
        }
    };
    Ok(json!({ "outcome": outcome, "modules": overview() }))
}

/// 从 `Outcome` 里取失败原因（不是失败就是 `None`）。
///
/// 为什么单独抽出来：`Outcome` 的变体在 `memory::enrich` 里，直接 `match` 会
/// 让本文件依赖那三个变体的具体形状；而这里只需要「失败了、原因是什么」这一个
/// 问题。`to_json()` 的输出是稳定契约（`status` / `error`），照它读更不容易漂。
fn outcome_error(outcome: &memory::enrich::Outcome) -> Option<String> {
    let value = outcome.to_json();
    if value.get("status").and_then(Value::as_str) != Some("failed") {
        return None;
    }
    Some(
        value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("记忆同步失败")
            .to_string(),
    )
}

/// 一次成功之后要写进状态的键：时间、本轮结论，**以及清掉上一次的 `lastError`**。
///
/// ── 为什么必须显式清（2026-12-11）──────────────────────────
/// `record_failure` 把 `lastError` 写进 kv，而成功分支从来没人把它写回去，
/// 于是那行红字**一直留着**：00:05 一次 TLS 抖动失败，00:13 同步完全成功
/// （日志：`下行 71707 行`），界面却仍然同时显示「下行 71707 行 · 内容无变化」
/// 和「上次错误：WebDAV MKCOL失败（TLS / 证书校验失败）」。
///
/// 代价实测过：用户据此认定同步坏了，排查方向被引去网络 / 证书 / 代理，
/// 连着三轮全跑偏。**过期的错误提示比没有提示更糟** —— 它是一条看起来
/// 很具体的假线索。
///
/// 用 `Value::Null` 覆盖而不是删键：`merge_state` 是逐键覆盖，删不掉键
/// （与 `record_failure` 抹 `result` 同一套理由）。
fn clear_error(patch: &mut Map<String, Value>) {
    patch.insert("lastError".to_string(), Value::Null);
}

/// 记一次失败：`lastError` 写进去，上一次的 `result` 抹掉。
///
/// 为什么抹 `result`：那两个字段在页面上是并列渲染的。留着旧的 `result`，用户
/// 会看到「上次失败：401」下面紧跟着「共 218 个文件 · 12.3MB」，分不清哪个是
/// 这一轮的结论。`lastAt` 保留 —— 它记的是「上一次跑的时刻」，失败也是一次跑。
fn record_failure(id: &str, error: &str) {
    let mut patch = Map::new();
    patch.insert("lastError".to_string(), json!(error));
    patch.insert("lastAt".to_string(), json!(logging::now_ms()));
    // 用 `Value::Null` 覆盖而不是删键：`merge_state` 是逐键覆盖，删不掉。
    patch.insert("result".to_string(), Value::Null);
    merge_state(id, patch);
    // 失败也进共用流水（2026-11-29）。页面那句「出问题时先看这里（含失败原因）」
    // 承诺的就是这个 —— 只记成功的话，技能仓库报 401 时日志里一条都没有，
    // 用户只能看到行内那行 `lastError`，翻不到历史。
    index::global().sync_log_add_module(
        id,
        &memory::store::device_id(),
        "error",
        error,
        false,
    );
}

// ── 连接 ─────────────────────────────────────────────────────

struct Endpoint {
    base_url: String,
    auth: webdav::WebDavAuth,
}

/// 复用记忆同步那一份地址与凭据（同一个 WebDAV 服务器，不该让用户在两个页面
/// 各填一遍 —— 那必然出现「记忆能同步、技能不能」这种无从解释的状态）。
fn endpoint() -> Result<Endpoint, String> {
    let (base_url, username, password) = memory::sync::webdav_endpoint();
    if username.trim().is_empty() {
        return Err("还没填 WebDAV 账号（本页最上面的「统一 WebDAV 服务器」）".to_string());
    }
    Ok(Endpoint {
        base_url,
        auth: webdav::auth_from_credentials(&username, &password),
    })
}

/// 把配置里的目录名切成 URL 段：`agent2api/agent2api-pool` → 两段。
///
/// ── 为什么必须切，不能整串当一段 ────────────────────────────
/// `url` crate 的 `path_segments_mut().push()` 会把 `/` **编码成 `%2F`** —— 官方
/// 文档原话是「except that `%` and `/` characters are also encoded」，示例
/// `.push("2/100%.png")` 得到 `2%2F100%25.png`。也就是说整串 push 进去，网盘上
/// 只会建出**一个名字里带斜杠的目录**，而不是两层目录。
///
/// 2026-12-10 的账就是这么做错的：记忆中枢那条链路用 `format!` 字符串拼接（真两
/// 层），本模块用 `push`（`%2F` 单段）。同一个配置值 `agent2api/agent2api-pool`
/// 被解释成两个不同位置，两台机器的界面都显示「同步成功」，数据却在两条平行线
/// 上，最后一台把另一台的 13 个账号清空了。
///
/// 切段口径收在 `sync_roots::segments_of`（全仓唯一一份）—— 本模块与
/// `memory::sync` 都调它，配置里的 `/` 才真的表示层级。
fn root_segments(root: &str) -> Vec<String> {
    sync_roots::segments_of(root)
}

/// 模块远端目录的 URL（**带尾斜杠**：列目录与拼文件名都以它为基础）。
fn module_dir_url(endpoint: &Endpoint, root: &str) -> Result<String, String> {
    let segments = root_segments(root);
    let url = webdav::build_remote_url(&endpoint.base_url, &segments)?;
    Ok(format!("{}/", url.trim_end_matches('/')))
}

fn ensure_module_dir(endpoint: &Endpoint, root: &str) -> Result<(), String> {
    let segments = root_segments(root);
    // 两层 `?`：`ensure_remote_directories` 返回 `Result<(), String>`，
    // `block_on` 又在外面套了一层 —— 见 `block_on` 的注释。
    //
    // 它内部是 `for depth in 1..=segments.len()` 逐级 MKCOL，所以父目录
    // （`agent2api`）不存在时会先把它建出来，再建子目录。这正是多层路径
    // 能成立的前提 —— 记忆那条链路就是因为只对最深一层发一次 MKCOL，
    // 父级缺失时报 `AncestorsNotFound`（409）。
    block_on(webdav::ensure_remote_directories(
        &endpoint.base_url,
        &segments,
        &endpoint.auth,
        "",
    ))??;
    Ok(())
}

// ── 目录树模块（技能仓库）────────────────────────────────────

/// 相对路径 → (hash, size)
type TreeIndex = BTreeMap<String, (String, u64)>;

fn short_hash(bytes: &[u8]) -> String {
    sha256_hex(bytes).chars().take(16).collect()
}

/// 扫一棵目录树，只收「相对路径 + 字节数」，**不读文件内容**。
///
/// 链接 / junction 一律跳过：技能的渠道目录里全是链接，跟进去会把「同一个技能
/// 的多份副本」都打进包，也会在两台机器之间来回放大。
///
/// ── 为什么先扫路径、再单独读一遍内容 ──────────────────────────
/// 上游只有两个用途：算总量（判断是否超单包上限）和决定要读哪些文件。
/// 如果扫描阶段就 `std::fs::read` 一遍，上行打包时又得读第二遍 —— 两次读之间
/// 文件被改（技能刚被另一个进程写入、收纳正在搬文件）就会出现「manifest 说
/// hash 是 A、包里装的是 B」，接收端按 A 判「内容一致」而永远不落地 B。
/// 所以扫描只看 `metadata().len()`，内容一律在 `read_index` 里读一次、用同一份
/// 字节既算 hash 又打包。
///
/// ── 为什么超预算要报错，而不是扫到一半就停 ────────────────────
/// 早先是 `if bytes.len() > *budget { return; }` —— 预算耗尽直接返回，索引里
/// 只留下一部分路径。那个不完整的索引会被下游当成「本机真实的树」：
///   · 基线按它重建 → 没扫到的路径从基线里消失；
///   · 下一轮那些路径变成「基线没有、本机没有、远端有」→ 判成「只有远端变了」
///     → 又把远端那份写回来；
///   · 再下一轮又超预算、又被截断 → 来回震荡，而且**一行日志都没有**。
/// 技能目录真的超过上限时，正确做法是明确报错让人去看（多半是把某个大目录
/// 当技能收进来了），而不是发一个半份的包出去。
fn walk_tree(
    dir: &Path,
    root: &Path,
    out: &mut Vec<(String, u64)>,
    budget: &mut usize,
) -> Result<(), String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        // Windows 的 junction 不是 `is_symlink()`（见 `skills_hub::scan` 的注释），
        // 所以这里用 `read_link` 兜一次。
        if meta.file_type().is_symlink() || std::fs::read_link(&path).is_ok() {
            continue;
        }
        if meta.is_dir() {
            walk_tree(&path, root, out, budget)?;
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let size = meta.len();
        if size as usize > *budget {
            return Err(format!(
                "目录总量超过单包上限 {} MB（在 {} 处越界），本次不同步",
                MAX_PACK_BYTES / 1024 / 1024,
                path.display()
            ));
        }
        *budget -= size as usize;
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        out.push((relative.to_string_lossy().replace('\\', "/"), size));
    }
    Ok(())
}

/// 本机目录树的路径清单（相对路径 + 字节数），已做总量检查。
fn tree_paths(root: &Path) -> Result<Vec<(String, u64)>, String> {
    let mut out = Vec::new();
    let mut budget = MAX_PACK_BYTES;
    walk_tree(root, root, &mut out, &mut budget)?;
    Ok(out)
}

/// 读一次本机目录树：同时拿到「路径 → (hash, size)」与「路径 → 字节」。
///
/// 两者必须出自**同一次读取**（理由见 `walk_tree`）。读不到的文件直接跳过，
/// 不出现在任何一个返回值里 —— 于是 manifest 声明的路径一定在包里有内容。
fn read_index(root: &Path) -> Result<(TreeIndex, BTreeMap<String, Vec<u8>>), String> {
    let paths = tree_paths(root)?;
    let mut index: TreeIndex = TreeIndex::new();
    let mut contents: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut total = 0usize;
    for (relative, _size) in paths {
        let full = root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
        let Ok(bytes) = std::fs::read(&full) else {
            continue;
        };
        total += bytes.len();
        // 扫描用的是 `metadata().len()`，文件在两次之间长大也可能越过上限 ——
        // 这里按真实字节再卡一次，避免发一个超过服务端限制的包。
        if total > MAX_PACK_BYTES {
            return Err(format!(
                "目录总量超过单包上限 {} MB（累计到 {} 时越界），本次不同步",
                MAX_PACK_BYTES / 1024 / 1024,
                relative
            ));
        }
        index.insert(relative.clone(), (short_hash(&bytes), bytes.len() as u64));
        contents.insert(relative, bytes);
    }
    Ok((index, contents))
}

/// 只要索引（下行合并需要「本机现在是什么状态」）。
fn tree_index(root: &Path) -> Result<TreeIndex, String> {
    Ok(read_index(root)?.0)
}

// ── 台账进包：构造与合并 ─────────────────────────────────────

/// 本机台账 → 包内台账。
///
/// 只挑「跨设备有意义」的字段：`mounts` / `health` 里是本机绝对路径，传过去
/// 只会让另一台机器把 A 机的链接当成自己的（AgentHub `:245` 同一条结论）。
///
/// 只保留**目录确实存在**的条目：技能被手动删了但台账残留时，推出去会让别的
/// 设备记一条打不开的技能。
fn build_ledger(device: &str, index: &TreeIndex) -> PackLedger {
    let manifest = skills_hub::load_manifest();
    let mut skills: BTreeMap<String, PackLedgerEntry> = BTreeMap::new();
    if let Some(map) = manifest.get("skills").and_then(Value::as_object) {
        for (name, entry) in map {
            // 目录里有没有 `name/SKILL.md`（不比对顶层目录名：技能目录内一层
            // 可能有子目录，顶层出现 `name/` 就说明真身还在）
            let present = index.keys().any(|path| {
                path.strip_prefix(name.as_str())
                    .map(|rest| rest.starts_with('/'))
                    .unwrap_or(false)
            });
            if !present {
                continue;
            }
            skills.insert(
                name.clone(),
                PackLedgerEntry {
                    skill_name: entry
                        .get("skillName")
                        .and_then(Value::as_str)
                        .unwrap_or(name)
                        .to_string(),
                    description: entry
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    version: entry
                        .get("version")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    tree_hash: entry
                        .get("treeHash")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    sources: entry
                        .get("sources")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                },
            );
        }
    }
    let deleted = manifest
        .get("deleted")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect::<BTreeMap<String, Value>>()
        })
        .unwrap_or_default();
    PackLedger {
        device: device.to_string(),
        created_at: logging::now_ms(),
        skills,
        deleted,
    }
}

/// 远端台账并进本机台账，返回补进来的条数。
///
/// ── 为什么不覆盖已有条目 ────────────────────────────────────
/// 本机条目带着 `mounts`（哪些渠道已挂、哪个被用户手动停用）。远端条目一律
/// `mounts: []`，盖上去等于把用户挂好的渠道全摘掉。所以这里是「只补不改」，
/// 与 `reconcile_mounts` 的「只补不删」同一取向。
///
/// ── 为什么还要根目录参数 ────────────────────────────────────
/// 远端台账可能是几轮之前的，那台机器删掉的技能在包里已无文件。只按台账补，
/// 会得到一条「列表里有、点开是空」的鬼技能。所以补之前先看 `root/<name>`
/// 是不是真目录。
fn merge_ledger(remote: &PackLedger, root: &Path) -> usize {
    let mut manifest = skills_hub::load_manifest();
    let known = manifest
        .get("skills")
        .and_then(Value::as_object)
        .map(|map| map.keys().cloned().collect::<BTreeSet<String>>())
        .unwrap_or_default();
    let tombstones = manifest
        .get("deleted")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut added = 0usize;
    for (name, entry) in &remote.skills {
        if known.contains(name) {
            continue;
        }
        // 本机立过墓碑（用户主动删过）→ 不因为远端还在就复活它
        if tombstones.contains_key(name) {
            continue;
        }
        let dir = root.join(name);
        if !dir.is_dir() {
            continue;
        }
        let record = json!({
            "name": name,
            "skillName": if entry.skill_name.is_empty() { name.as_str() } else { entry.skill_name.as_str() },
            "description": entry.description,
            "version": entry.version,
            "treeHash": entry.tree_hash,
            "sources": entry.sources,
            "mounts": [],
            "mergeHistory": [{
                "at": skills_hub::now_iso(),
                "action": "ledger-import",
                "detail": format!("从设备 {} 的同步包补入台账", remote.device),
            }],
        });
        if let Some(map) = manifest.get_mut("skills").and_then(Value::as_object_mut) {
            map.insert(name.clone(), record);
        }
        added += 1;
    }
    if added > 0 {
        if let Err(error) = skills_hub::save_manifest(&manifest) {
            logging::log(
                "[SyncModule]",
                &format!("⚠️ 台账合并写盘失败（{added} 条未落库）：{error}"),
            );
            return 0;
        }
        // 台账变了 → 规划缓存必须清，否则页面还按旧台账算「中央未登记」
        skills_hub::invalidate();
    }
    added
}

/// 同步包里的清单（与记忆同步包同形：路径 → hash/size）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PackManifest {
    device: String,
    #[serde(default)]
    name: String,
    created_at: i64,
    files: BTreeMap<String, PackEntry>,
}

/// ── 台账也进包（2026-11-29）──────────────────────────────────
///
/// 早先只传技能树，不传台账。新电脑同步完磁盘上有 108 个技能目录，但
/// `manifest.json` 是空的 —— `visibleSkills = 扫描 ∪ 台账`，渠道里又还没挂载，
/// 于是技能库显示 0 个，全部落进「中央未登记」，要先点一次「一键处理」才看得见。
///
/// AgentHub 的做法是同步包里带台账、只把 `mounts` 抹掉（挂载是纯本机概念）。
/// 这里对齐它，但**文件名必须换**：包内的 `manifest.json` 已经被「路径 → hash」
/// 的文件清单占用了，同名会解析成脏清单并静默丢掉台账。所以叫
/// `skills-ledger.json`，且 `unpack_tree` 明确把它从 `files` 里剔除（否则它会
/// 被当成技能文件写到 `<技能根>/skills-ledger.json`）。
const LEDGER_ENTRY: &str = "skills-ledger.json";

/// 同步包内台账的形状。只带「跨设备有意义」的字段：来源与变更历史；
/// `mounts` / `health` 一律不带 —— 它们含本机绝对路径，传过去只会让另一台
/// 机器把 A 机的链接当成自己的。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PackLedgerEntry {
    #[serde(default)]
    skill_name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    tree_hash: String,
    #[serde(default)]
    sources: Vec<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PackLedger {
    device: String,
    #[serde(default)]
    created_at: i64,
    /// 技能名 → 条目
    skills: BTreeMap<String, PackLedgerEntry>,
    /// 墓碑：其他设备删过的，本机也不该再收纳回来
    #[serde(default)]
    deleted: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PackEntry {
    hash: String,
    size: u64,
}

fn pack_tree(
    manifest: &PackManifest,
    ledger: &PackLedger,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<u8>, String> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = Builder::new(encoder);
    let text = serde_json::to_vec_pretty(manifest).map_err(|error| error.to_string())?;
    append(&mut builder, "manifest.json", &text)?;
    // 台账紧跟着清单写：解包时两者都在包头，读的人一眼能看出包里有两个 JSON。
    let ledger_text = serde_json::to_vec_pretty(ledger).map_err(|error| error.to_string())?;
    append(&mut builder, LEDGER_ENTRY, &ledger_text)?;
    for (path, bytes) in files {
        append(&mut builder, path, bytes)?;
    }
    let encoder = builder.into_inner().map_err(|error| format!("打包失败：{error}"))?;
    encoder.finish().map_err(|error| format!("压缩失败：{error}"))
}

fn append<W: Write>(builder: &mut Builder<W>, path: &str, bytes: &[u8]) -> Result<(), String> {
    let mut header = Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(logging::now_ms().max(0) as u64 / 1000);
    header.set_cksum();
    builder
        .append_data(&mut header, path, bytes)
        .map_err(|error| format!("写入 {path} 失败：{error}"))
}

fn unpack_tree(
    bytes: &[u8],
) -> Result<(PackManifest, Option<PackLedger>, BTreeMap<String, Vec<u8>>), String> {
    let decoder = GzDecoder::new(bytes);
    let mut archive = Archive::new(decoder);
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut manifest: Option<PackManifest> = None;
    let mut ledger: Option<PackLedger> = None;
    let entries = archive
        .entries()
        .map_err(|error| format!("读取同步包失败：{error}"))?;
    for entry in entries.flatten() {
        let path = entry
            .path()
            .map_err(|error| format!("同步包条目路径非法：{error}"))?
            .to_string_lossy()
            .replace('\\', "/");
        // 包来自别的设备：`..` 能写到技能目录外面去
        if path.split('/').any(|part| part == ".." || part.is_empty()) {
            return Err(format!("同步包里的路径非法：{path}"));
        }
        let mut buffer = Vec::new();
        let mut reader = entry;
        reader
            .read_to_end(&mut buffer)
            .map_err(|error| format!("读取同步包条目失败：{error}"))?;
        if path == "manifest.json" {
            manifest = serde_json::from_slice(&buffer).ok();
            continue;
        }
        if path == LEDGER_ENTRY {
            ledger = serde_json::from_slice(&buffer).ok();
            continue;
        }
        files.insert(path, buffer);
    }
    let manifest = manifest.ok_or_else(|| "同步包缺少 manifest.json".to_string())?;
    Ok((manifest, ledger, files))
}

struct TreeMerge {
    down: Vec<(String, Vec<u8>)>,
    delete: Vec<String>,
    conflicts: Vec<String>,
}

/// 三方合并，规则与 `memory::sync::merge` 同口径（那边有完整论证）：
/// 两边一致 → 无事；只有远端变 → 采纳远端；只有本地变 → 保留本地；两边都变 → 冲突。
fn merge_tree(
    base: &BTreeMap<String, String>,
    local: &TreeIndex,
    remote: &BTreeMap<String, PackEntry>,
    remote_files: &BTreeMap<String, Vec<u8>>,
) -> TreeMerge {
    let mut down = Vec::new();
    let mut delete = Vec::new();
    let mut conflicts = Vec::new();
    let mut paths: BTreeSet<&String> = BTreeSet::new();
    paths.extend(base.keys());
    paths.extend(local.keys());
    paths.extend(remote.keys());

    for path in paths {
        let base_hash = base.get(path).map(String::as_str);
        let local_hash = local.get(path).map(|item| item.0.as_str());
        let remote_hash = remote.get(path).map(|item| item.hash.as_str());
        if local_hash == remote_hash {
            continue;
        }
        let local_changed = local_hash != base_hash;
        let remote_changed = remote_hash != base_hash;
        match (local_hash, remote_hash, local_changed, remote_changed) {
            // 远端删了、本地没动 → 本地跟着删
            (_, None, false, true) => delete.push(path.clone()),
            // 远端有内容、本地没动 → 采纳远端
            (_, Some(_), false, true) => {
                if let Some(bytes) = remote_files.get(path) {
                    down.push((path.clone(), bytes.clone()));
                }
            }
            // 只有本地变了 → 保留本地，上行推上去
            (_, _, true, false) => {}
            // 两边都变了 → 保留本机并计数（理由见模块头）
            _ => conflicts.push(path.clone()),
        }
    }
    TreeMerge {
        down,
        delete,
        conflicts,
    }
}

fn write_tree_file(root: &Path, relative: &str, bytes: &[u8]) -> bool {
    let target = root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
    if let Some(parent) = target.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    // 先写临时文件再改名：中途失败不会留下半份 SKILL.md 被当成可用技能。
    //
    // 临时名不能用 `with_extension`：它会把 `SKILL.md` 变成 `SKILL.agent2api-tmp`，
    // 也就是**换掉了扩展名**；同一个目录里若同时有 `SKILL.md` 与 `SKILL.json`，
    // 两个临时名会撞在一起（都成了 `SKILL.agent2api-tmp`），后写的覆盖先写的，
    // 结果是一个内容错乱的文件被改名成其中一个正式文件名。
    // 改成「在文件名后面追加后缀」：`SKILL.md.agent2api-tmp`，对任意文件名唯一。
    let mut tmp_name = target.file_name().map(|name| name.to_os_string()).unwrap_or_default();
    tmp_name.push(".agent2api-tmp");
    let tmp = target.with_file_name(tmp_name);
    if std::fs::write(&tmp, bytes).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    match std::fs::rename(&tmp, &target) {
        Ok(()) => true,
        Err(_) => {
            let _ = std::fs::remove_file(&tmp);
            false
        }
    }
}

fn own_pack_name(device: &str) -> String {
    format!("{device}.tar.gz")
}

// ── 裁决目录树模块的冲突（2026-11-29）────────────────────────

/// 裁决一条**目录树模块**（技能仓库）的冲突。`resolution` = `local` / `remote` / `ignore`。
///
/// ── 为什么不能复用记忆那套 `memory::sync::resolve_conflict` ──────
/// 记忆的裁决实现里写死了三件记忆专属的事：基线在 `sync_state` 的
/// `sync.base.manifest`、文件路径走 `store::abs()`、删文件先进 `sync-trash/`。
/// 技能仓库的基线在 `syncModuleState.<id>.base`、路径相对 `skills_dir()`、
/// 删文件没有回收站语义。硬套会让「保留本地」把技能写进记忆目录。
///
/// ── 三种裁决各自的基线口径（与记忆同一条推理）─────────────────
/// `local`：基线记**远端那一侧**的版本。记本地当前版会让下一轮判成「远端改了」
/// 把裁决结果覆盖回去（记忆那边有完整论证，见 `resolve_conflict`）。
/// `remote`：把远端内容写进本地，基线记远端那一版 —— 此刻两边一致。
/// `ignore`：不碰文件，只把这条路径从队列里消掉。目录树通道**没有**记忆那种
/// 持久跳过名单（它每一轮都重新三方比对），所以这里只能关掉这一次；
/// 下一轮若两边仍不同会再次入队 —— 这一点如实反映在返回文案里，不假装它是永久的。
pub fn resolve_tree_conflict(
    id: &str,
    path: &str,
    resolution: &str,
    device: &str,
    remote_hash: Option<&str>,
) -> Result<(), String> {
    let root = skills_hub::skills_dir();
    let mut base = load_base(id);
    match resolution {
        "ignore" => {
            // 只关队列，不动文件、不动基线。下一轮会重新判定 —— 见上面注释。
        }
        "local" => {
            // 基线记远端那一侧：远端没有这个文件（哈希为 None）时把基线里的这条
            // 摘掉，「远端没有它」本身就是远端当前状态。
            match remote_hash {
                Some(hash) => {
                    base.insert(path.to_string(), hash.to_string());
                }
                None => {
                    base.remove(path);
                }
            }
        }
        "remote" => {
            // 取远端内容：重新拉一次那个模块的包，把这一条写下来。
            let endpoint = endpoint()?;
            let root_name = sync_roots::root_of(id);
            let dir_url = module_dir_url(&endpoint, &root_name)?;
            // 只跳过**本机自己**的包：冲突行的 `device` 是远端那一侧，
            // 拿它当「要跳过的包」会把真正该读的那份跳掉。
            let local_device = memory::store::device_id();
            let mut found: Option<Vec<u8>> = None;
            for (name, _modified) in block_on(webdav::list_files(&dir_url, &endpoint.auth, ""))?? {
                if !name.ends_with(".tar.gz") || name == own_pack_name(&local_device) {
                    continue;
                }
                let file_url = format!("{dir_url}{name}");
                let Some(bytes) = block_on(webdav::get_bytes(&file_url, &endpoint.auth, MAX_PACK_BYTES, ""))?? else {
                    continue;
                };
                // 台账那一项这里用不到（冲突裁决只取文件内容），丢弃即可。
                let Ok((manifest, _ledger, files)) = unpack_tree(&bytes) else {
                    continue;
                };
                // 以冲突行里记的哈希为准，而不是「包里有没有这个路径」：
                // 后者分不清「远端删了」与「包不完整」，拿它做删除判断会在一次
                // 传输截断时删掉用户的文件（记忆那边有同一段论证）。
                let Some(entry) = manifest.files.get(path) else {
                    continue;
                };
                if remote_hash.is_some_and(|hash| hash != entry.hash) {
                    // 远端这一版在入队之后又变了：不能按旧哈希写，否则写下去的
                    // 内容与基线对不上，下一轮又成冲突。
                    continue;
                }
                if let Some(content) = files.get(path) {
                    found = Some(content.clone());
                }
            }
            match (remote_hash, found) {
                (Some(_), Some(bytes)) => {
                    if !write_tree_file(&root, path, &bytes) {
                        return Err(format!("写入 {path} 失败"));
                    }
                    // 与 `hash_tree()` / `read_index()` 同一口径：短哈希 16 字符。
                    // 用别的哈希函数会让基线与扫描结果对不上，下一轮又判成冲突。
                    base.insert(path.to_string(), short_hash(&bytes));
                }
                (None, _) => {
                    // 远端删了这个文件 → 本地跟着删。
                    let target = root.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
                    let _ = std::fs::remove_file(&target);
                    base.remove(path);
                }
                (Some(_), None) => {
                    return Err(format!(
                        "远端包里缺 {path} 的内容（清单里有、包里读不到），为防误删未改动本地；请重新同步后再裁决"
                    ));
                }
            }
        }
        other => return Err(format!("未知的裁决方式：{other}")),
    }
    let mut patch = Map::new();
    patch.insert("base".to_string(), json!(base));
    merge_state(id, patch);
    index::global().sync_log_add_module(
        id,
        &memory::store::device_id(),
        "conflict",
        &format!("{path} → {resolution}"),
        true,
    );
    Ok(())
}

/// 上一轮记下的基线（路径 → hash）。
fn load_base(id: &str) -> BTreeMap<String, String> {
    state_of(id)
        .get("base")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(key, value)| value.as_str().map(|text| (key.clone(), text.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

fn run_tree(id: &str, label: &str) -> Result<Value, String> {
    let endpoint = endpoint()?;
    let root_name = sync_roots::root_of(id);
    ensure_module_dir(&endpoint, &root_name)?;
    let dir_url = module_dir_url(&endpoint, &root_name)?;

    let root = skills_hub::skills_dir();
    // 新电脑第一次同步时技能目录还不存在。早先这里直接报错返回，等于「同步
    // 这一步在新机器上永远走不通」，用户必须先去别处手动建空目录 —— 而技能
    // 仓库页根本没有「建目录」的入口。改成就地建出来：下载分支本来就要往这里
    // 写文件，先建空目录不改变语义，只是把「必须先手动做的那一步」去掉。
    if !root.is_dir() {
        std::fs::create_dir_all(&root)
            .map_err(|error| format!("{label}目录创建失败：{}（{error}）", root.display()))?;
    }
    let device = memory::store::device_id();
    let base = load_base(id);
    // 基线不在这里初始化：它在同步末尾按「本机最终的树」整份重建（见下面的
    // 注释）。先占一个空 map 再整体覆盖会触发 `unused_assignments` —— 而且
    // 那个空 map 一旦被漏用，就会静默把整份基线清空。

    let mut pulled = 0usize;
    let mut deleted = 0usize;
    let mut conflict_paths: BTreeSet<String> = BTreeSet::new();

    // ── 下行 ──
    //
    // ── 为什么先把所有包读进内存、合并成一份，再统一落盘 ──────────
    // 早先是「每个包一轮：读本机 → 合并 → 写盘 → 删文件」，`base` 在循环外只有
    // 一份。三台设备时这就是顺序依赖：
    //   · 设备 A 的包删了 `x.md`（A 那边确实删了）→ 本机跟着删；
    //   · 设备 B 的包还是旧状态、仍带 `x.md` → 对 B 来说 `x.md` 是「远端有、本地
    //     没有、基线有」，于是判成「远端删了」→ 又被删一次；但如果反过来顺序，
    //     先读 B 会把 `x.md` 写回来，再读 A 又删掉 —— 最终结果取决于
    //     PROPFIND 的返回顺序。
    // 更糟的是每一轮都用「合并后的本机」重新算，把上一轮从 A 拉下来的文件
    // 当成「本机本来就有」，于是 B 的旧状态被判成「本机独有」→ 反而推回去。
    //
    // 正确做法是：远端有多份包时，先按路径取**最新修改**的那份作为「远端视图」
    // （`getlastmodified`，`list_files` 已经返回），再与基线、本机做一次合并。
    // 这一轮只落盘一次，与包的出现顺序无关。
    let packs = block_on(webdav::list_files(&dir_url, &endpoint.auth, ""))??;

    // 路径 → (该路径最新的包名, 修改时刻, 该包里的内容)
    let mut remote_view: BTreeMap<String, PackEntry> = BTreeMap::new();
    let mut remote_files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    // 路径 → 它来自哪个包的修改时刻（用来在重复路径之间取最新）
    let mut remote_at: BTreeMap<String, i64> = BTreeMap::new();
    // 远端台账（取自最新的那个包）+ 它的时刻（判「哪个包的台账更新」）
    let mut remote_ledger: Option<PackLedger> = None;
    let mut ledger_at: Option<i64> = None;
    // 本轮参与的包：只要有一个包解不开，就不该拿「不完整的远端视图」去删本机
    let mut packs_read = 0usize;

    for (name, modified) in packs {
        if !name.ends_with(".tar.gz") || name == own_pack_name(&device) {
            continue;
        }
        let file_url = format!("{dir_url}{name}");
        // 两层 `?`（理由同 `run_tables` 那一处）：`block_on` 的外层 + WebDAV 的内层
        let bytes = match block_on(webdav::get_bytes(&file_url, &endpoint.auth, MAX_PACK_BYTES, ""))?? {
            Some(bytes) => bytes,
            None => continue,
        };
        let (manifest, pack_ledger, files) = match unpack_tree(&bytes) {
            Ok(pair) => pair,
            Err(error) => {
                logging::log("[SyncModule]", &format!("⚠️ {label} 解包 {name} 失败：{error}"));
                continue;
            }
        };
        // 清单说有 N 个文件、包里一个都读不到 = 上传中断。这时合并会得出
        // 「远端把这一百个全删了」，跟着删就是一次跨设备批量误删。
        if !manifest.files.is_empty() && files.is_empty() {
            logging::log(
                "[SyncModule]",
                &format!("⚠️ {label} 的包 {name} 清单与内容不一致，本轮跳过该设备"),
            );
            continue;
        }
        packs_read += 1;
        for (path, entry) in &manifest.files {
            let newer = remote_at.get(path).is_none_or(|at| modified >= *at);
            if !newer {
                continue;
            }
            remote_at.insert(path.clone(), modified);
            remote_view.insert(path.clone(), entry.clone());
            if let Some(content) = files.get(path) {
                remote_files.insert(path.clone(), content.clone());
            }
        }
        // 台账：只在「文件清单来自最新那个包」时采纳，避免旧包把新台账盖回去。
        // 判据不是包名而是 `modified` —— 记下当前 `remote_ledger` 来自哪个时刻。
        if let Some(ledger) = pack_ledger {
            let newer = ledger_at.is_none_or(|at| modified >= at);
            if newer {
                ledger_at = Some(modified);
                remote_ledger = Some(ledger);
            }
        }
    }

    // 一个包都没读到（远端空目录，或全都不认识）→ 只上行，不做删除判断。
    // `merge_tree` 拿到空 remote 会认为「远端把所有文件都删了」，那是错的：
    // 「读不到」与「远端确实为空」在这里无法区分，所以宁可不删。
    if packs_read > 0 {
        let local = tree_index(&root)?;
        let merged = merge_tree(&base, &local, &remote_view, &remote_files);
        // 与记忆同一条守卫：一轮删掉一半以上且至少 10 个 → 停下问人
        if let Some(message) = memory::sync::bulk_delete_guard(local.len(), merged.delete.len()) {
            return Err(message);
        }
        for (path, bytes) in &merged.down {
            if write_tree_file(&root, path, bytes) {
                pulled += 1;
            }
        }
        for path in &merged.delete {
            let target = root.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
            if std::fs::remove_file(&target).is_ok() {
                deleted += 1;
            }
        }
        // ── 冲突落进共用队列（2026-11-29）────────────────────────
        //
        // 早先这里只 `conflict_paths.extend(...)` 然后把个数塞进 `result.conflicts`，
        // 页面「冲突裁决」那张卡因此对技能仓库完全不存在 —— 它读的是
        // `sync_conflict` 表，而这张表当时只有记忆会写。用户看到的是「0 条待裁决」，
        // 而技能仓库其实有冲突没处理。
        //
        // 入队时带上模块 id，裁决时按模块分派回写（记忆走基线 + 文件，技能走
        // 目录树基线）。远端那一侧的内容此刻就在 `remote_files` 里，顺手把体积
        // 记下来，裁决「保留本地」时要拿它写基线。
        for path in &merged.conflicts {
            let local_hash = local.get(path).map(|item| item.0.as_str());
            let remote_entry = remote_view.get(path);
            index::global().conflict_enqueue(
                id,
                path,
                &device,
                local_hash,
                remote_entry.map(|entry| entry.hash.as_str()),
                remote_entry.map(|entry| entry.size).unwrap_or(0),
                base.get(path).map(String::as_str),
                "本地与远端都改过同一份文件",
            );
        }
        conflict_paths.extend(merged.conflicts.iter().cloned());
    }

    // ── 合并远端台账（必须在算 `index` 之前）────────────────────
    //
    // 顺序很关键：先把远端台账并进本机台账。并完之后上行读树，`index` 不含
    // 刚补进来的条目 —— 不会把「只有台账没有文件」的鬼条目推出去。
    //
    // 只并「远端有、本机台账没有」的条目。本机已有的条目**一律不动**：它带着
    // 本机的 `mounts` 与 `mergeHistory`，被远端的空 `mounts` 盖掉就等于把用户
    // 已经挂好的渠道全摘了 —— 那正是 AgentHub 要在 `:704` 显式写 `mounts: []`
    // 的原因（它没有「本机已有」这一支，只能全抹）。
    //
    // 同时要求技能目录真的存在（`root/<name>` 是目录）：远端台账可能有条目
    // 而文件没传全（上传中断的旧包），凭空记一条会让技能库多出打不开的行。
    let ledger_merged = match &remote_ledger {
        Some(remote) => merge_ledger(remote, &root),
        None => 0,
    };

    // ── 上行 ──
    // `read_index` 一次读到位：hash 与包内字节出自同一次读取，manifest 与内容
    // 不可能互相矛盾（理由见 `walk_tree` 的注释）。
    let (index, contents) = read_index(&root)?;
    let manifest = PackManifest {
        device: device.clone(),
        name: memory::store::hostname(),
        created_at: logging::now_ms(),
        files: index
            .iter()
            .map(|(path, (hash, size))| {
                (
                    path.clone(),
                    PackEntry {
                        hash: hash.clone(),
                        size: *size,
                    },
                )
            })
            .collect(),
    };
    let ledger = build_ledger(&device, &index);
    let packed = pack_tree(&manifest, &ledger, &contents)?;
    let packed_len = packed.len();
    let pack_url = format!("{dir_url}{}", own_pack_name(&device));
    block_on(webdav::put_bytes(&pack_url, &endpoint.auth, packed, "application/gzip", ""))??;

    // ── 基线：只记「两边一致的状态」──
    //
    // 直接**按本机当前的树重建**，而不是在旧基线上做增改：
    // 旧写法 `next_base` 从 `base.clone()` 起，只往里插本机现有的路径。于是
    // 「本机删了、远端也删了」的路径会作为幽灵留在基线里 —— 之后每一轮都判成
    // 「只有本地变了（本地没了）」，虽然结果正确，但基线会随使用时间无限增长，
    // 而且一旦那台设备重装（拿到空基线），幽灵路径会被判成「远端删了、本地没动」
    // 之外的情形，结论就取决于它当初是被谁删的。
    //
    // 冲突路径必须从基线里摘掉：记成「已一致」之后，下一轮 `local == base`，
    // 于是判成「只有远端变了」→ 用远端覆盖本机刚编辑的那份，冲突从此看不见。
    let mut next_base: BTreeMap<String, String> = index
        .iter()
        .map(|(path, (hash, _size))| (path.clone(), hash.clone()))
        .collect();
    for path in &conflict_paths {
        next_base.remove(path);
    }
    // ── 还挂着的待裁决路径也要摘掉（2026-11-29 补）──────────────
    //
    // 只摘「本轮新出现的冲突」不够：上一轮入队、这一轮恰好没进 `merged.conflicts`
    // 的路径（远端那一版被第三台设备覆盖成了与本机一致、或远端删了它），会按
    // 「本机当前版本」写进基线。写进去之后下一轮 merge 得到 `local == base`，
    // 于是判成「只有远端变了」→ 用远端覆盖本机，用户在队列里那条待裁决被静默
    // 撤销，而界面上它仍然挂着。
    //
    // 这与记忆那边 `conflicted_paths()` 是同一条论证（那里写着「漏掉一条，它的
    // 本地哈希就会留在基线里」）。按模块查，不能拿全表：别的模块的路径与本模块
    // 无关，误删只会让本模块的文件被当成「新增」重推一遍。
    for path in index::global().conflict_pending_paths(id) {
        next_base.remove(&path);
    }

    let result = json!({
        "pulled": pulled,
        "deleted": deleted,
        "conflicts": conflict_paths.len(),
        "files": index.len(),
        "bytes": packed_len,
        "ledgerMerged": ledger_merged,
        "root": root_name,
        "localDir": root.to_string_lossy(),
    });
    let mut patch = Map::new();
    patch.insert("base".to_string(), json!(next_base));
    patch.insert("lastAt".to_string(), json!(logging::now_ms()));
    patch.insert("result".to_string(), result.clone());
    // 成功就把上一次的红字抹掉 —— 留着它等于让用户继续对着一条已经作废的
    // 错误排查（见 `clear_error` 的说明）。
    clear_error(&mut patch);
    merge_state(id, patch);
    logging::log(
        "[SyncModule]",
        &format!(
            "{label} 同步完成：下行 {pulled} 个 / 删除 {deleted} 个 / 冲突 {} 个 / 上传 {packed_len} 字节",
            conflict_paths.len()
        ),
    );
    // 共用流水（2026-11-29）：页面「同步日志」原先只读记忆写的那张表，技能仓库
    // 每次同步在这里一行都没有，于是那张卡对技能仓库等于不存在。收尾写一行，
    // 与记忆同一种粒度（一次同步一条），失败另有 `record_failure` 那条通道。
    index::global().sync_log_add_module(
        id,
        &device,
        "push",
        &format!(
            "下行 {pulled} 个 / 删除 {deleted} 个 / 冲突 {} 个 / 补台账 {ledger_merged} 条 / 上传 {packed_len} 字节",
            conflict_paths.len()
        ),
        true,
    );
    Ok(json!({ "status": "done", "result": result }))
}

// ── 表类模块（用量统计 / 号池管家）───────────────────────────

/// 表快照（与云同步的 `Snapshot` 同形，但**不含**密钥信封与同步密码那一层：
/// 这里落的是用户自己的 WebDAV 目录，凭据就是 WebDAV 账号本身）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TablePack {
    format: String,
    version: u32,
    exported_at: i64,
    device: String,
    /// 内容哈希（不含 `exportedAt`）：内容一样就不重传，见模块头「打乒乓」
    hash: String,
    tables: BTreeMap<String, Vec<Map<String, Value>>>,
    kv: BTreeMap<String, String>,
    /// 这份包里的凭据列是否已经用**传输钥**封装（见「账号凭证的传输层换钥」）。
    ///
    /// ── 为什么必须要这个标记，不能靠「试着解一下」──────────────
    /// 2026-12-11 之前上传的包，`accounts.data` 是用上传方那台机器的
    /// `account.key` 封的。那种包在别的机器上**永远解不开**，而它与新包的
    /// 字节形态完全一样（都是 `enc1:`）。只靠「解失败」来判断的话，区分不了
    /// 这两种原因：
    ///   · 包是新的、口令改了 → 提示「口令不一致」是对的；
    ///   · 包是旧的、根本没换过钥 → 提示「口令不一致」就是误导，用户会去改
    ///     口令，越改越糟（改口令反而让新包也解不开）。
    /// 显式标记把这两条路分开：没有这个标记 = 旧包，处置办法是「让上传它的
    /// 那台机器升级后重新同步一次」。
    ///
    /// `#[serde(default)]` 是必须的：旧包没有这个字段，反序列化不能因此失败 ——
    /// 那会让「旧包」这个要诊断的对象直接消失。
    #[serde(default)]
    sealed: bool,
}

const TABLE_FORMAT: &str = "agent2api-module-snapshot";
const TABLE_VERSION: u32 = 1;

/// 号池管家除了账号表，还要带走池子本身的配置（节点 / 端口范围 / 订阅）。
fn table_kv_keys(id: &str) -> &'static [&'static str] {
    match id {
        "pool" => &["proxyPool", "proxySettings", "subscriptions"],
        _ => &[],
    }
}

// ── 账号凭证的传输层换钥 ──────────────────────────────────────
//
// 号池快照里的 `accounts.data` 是 `enc1:` 信封，钥是本机的 `account.key`。
// 两台机器的 `account.key` 是各自随机生成的，所以**原样搬运等于搬了一堆
// 对方解不开的密文**：另一台机器读出来全是 `DecodeError::Key`，而
// `decode_many` 是静默跳过，界面就只剩「暂无账号」。
//
// 三条路，只有第三条是对的：
//   · 把 `account.key` 一起传上去 —— 等于把全部账号的钥匙明文放在第三方网盘；
//   · 让对方装我这把钥（`install_key`）—— 对方的**原有**账号会立刻全部解不开
//     （它们是用对方那把钥封的），一次同步毁掉两边的数据；
//   · **换钥**：上传前用「两台机器都能算出来的钥」重封，下载后再用本机钥
//     重封回库里。库里始终是各机自己的钥，网盘上那份由 WebDAV 凭据保护。
//
// 第三把钥来自 `cloud_sync::keyfile::derive_transport_key`：WebDAV 的
// username + password + 固定盐。两台机器要连同一个目录，凭据必然相同，
// 于是派生结果也相同 —— 这是本方案唯一依赖的前提。

/// 需要换钥的列：账号表的 `data` 是唯一一个整列都是凭据信封的地方。
const SEALED_COLUMNS: &[(&str, &str)] = &[("accounts", "data")];

/// 换钥所需的那把钥；没配 WebDAV 凭据时 None（此时同步本来就跑不起来）。
///
/// ── 为什么必须缓存 ──────────────────────────────────────────
/// 派生怕是 PBKDF2 210000 次迭代，单次约 100~200ms。一轮同步里它会被调用
/// **两次**（下行一次、上行一次），而这个函数还会被反复调用于每个模块。
/// 不缓存的话，号池同步光派生密钥就要多花近半秒，且纯属重复计算。
///
/// 缓存键包含 username 与 password 的摘要：凭据一改就必须重新派生，
/// 否则用户改完口令还在用旧钥，症状是「改了密码反而同步坏了」。
fn transport_key() -> Option<[u8; 32]> {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<Option<(String, [u8; 32])>>> = OnceLock::new();

    let (_base, username, password) = memory::sync::webdav_endpoint();
    let username = username.trim().to_string();
    if username.is_empty() {
        return None;
    }
    // 指纹用 sha256 而不是拼原文：口令不该在内存里多留一份明文副本。
    let stamp = sha256_hex(format!("{username}\u{0}{password}").as_bytes());
    let slot = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = slot.lock() {
        if let Some((cached_stamp, key)) = guard.as_ref() {
            if *cached_stamp == stamp {
                return Some(*key);
            }
        }
    }
    let key = crate::server::core::cloud_sync::keyfile::derive_transport_key(&username, &password);
    if let Ok(mut guard) = slot.lock() {
        *guard = Some((stamp, key));
    }
    Some(key)
}

/// 上行：把本机钥封的凭据改成传输钥封的（就地改 `pack`）。
///
/// 返回「成功换钥的行数」。解不开的行**保留原样**并计数：那说明本机自己的
/// 库有不一致（`account.key` 换过），此时把它丢掉等于借着同步删数据，
/// 留在包里至少原样传过去，由对方那条链路去报错。
fn reseal_for_upload(pack: &mut TablePack, key: &[u8; 32]) -> (usize, usize) {
    let mut done = 0usize;
    let mut failed = 0usize;
    for (table, column) in SEALED_COLUMNS {
        let Some(rows) = pack.tables.get_mut(*table) else {
            continue;
        };
        for row in rows.iter_mut() {
            let Some(text) = row.get(*column).and_then(Value::as_str) else {
                continue;
            };
            if !crypto::is_envelope(text) {
                continue;
            }
            // 本机钥解 → 传输钥封。用 `open`（走 `account.key`）而不是
            // `open_with_key`：这里要的正是「本机这一把」。
            match crypto::open(text, crypto::SecretScope::Accounts) {
                Ok(plain) => match crate::server::core::cloud_sync::keyfile::seal_with_derived(&plain, key) {
                    Ok(sealed) => {
                        row.insert((*column).to_string(), Value::String(sealed));
                        done += 1;
                    }
                    Err(_) => failed += 1,
                },
                Err(_) => failed += 1,
            }
        }
    }
    (done, failed)
}

/// 这份包里是否存在「需要换钥」的列（有的话才谈得上 `sealed: true`）。
fn has_sealed_column(pack: &TablePack) -> bool {
    SEALED_COLUMNS.iter().any(|(table, column)| {
        pack.tables.get(*table).is_some_and(|rows| {
            rows.iter().any(|row| {
                row.get(*column)
                    .and_then(Value::as_str)
                    .is_some_and(crypto::is_envelope)
            })
        })
    })
}

/// 下行：把传输钥封的凭据改回本机钥封的（就地改 `pack`，写库前调用）。
///
/// 与 `reseal_for_upload` 严格对称。这里**必须**在写库之前做：写进去的密文
/// 只能用本机 `account.key` 解开，否则又是一次「同步成功但账号页空的」。
fn reseal_for_local(pack: &mut TablePack, key: &[u8; 32]) -> Result<usize, String> {
    let mut done = 0usize;
    for (table, column) in SEALED_COLUMNS {
        let Some(rows) = pack.tables.get_mut(*table) else {
            continue;
        };
        for row in rows.iter_mut() {
            let Some(text) = row.get(*column).and_then(Value::as_str) else {
                continue;
            };
            if !crypto::is_envelope(text) {
                continue;
            }
            // 先按传输钥解；解不开说明这份包不是这个凭据封的（改过 WebDAV
            // 口令 / 包被别的东西覆盖过）。**整包失败**而不是跳过这一行：
            // 跳过会留下一批解不开的行，而那批行进库后就是「账号页空」。
            let plain = crate::server::core::cloud_sync::keyfile::open_with_derived(text, key)?;
            let sealed = crypto::seal(&plain, crypto::SecretScope::Accounts)?;
            row.insert((*column).to_string(), Value::String(sealed));
            done += 1;
        }
    }
    Ok(done)
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn table_columns(conn: &rusqlite::Connection, table: &str) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({})", quote(table)))
        .map_err(|error| format!("读取 {table} 表结构失败：{error}"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|error| format!("读取 {table} 表结构失败：{error}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|error| format!("读取 {table} 表结构失败：{error}"))?);
    }
    Ok(out)
}

fn read_table(conn: &rusqlite::Connection, table: &str) -> Result<Vec<Map<String, Value>>, String> {
    let columns = table_columns(conn, table)?;
    if columns.is_empty() {
        return Ok(Vec::new());
    }
    let list = columns.iter().map(|c| quote(c)).collect::<Vec<_>>().join(", ");
    let mut stmt = conn
        .prepare(&format!("SELECT {list} FROM {}", quote(table)))
        .map_err(|error| format!("读取 {table} 失败：{error}"))?;
    let rows = stmt
        .query_map([], |row| {
            let mut out = Map::new();
            for (index, column) in columns.iter().enumerate() {
                out.insert(column.clone(), sql_to_json(row, index));
            }
            Ok(out)
        })
        .map_err(|error| format!("读取 {table} 失败：{error}"))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|error| format!("读取 {table} 失败：{error}"))?);
    }
    Ok(out)
}

fn sql_to_json(row: &rusqlite::Row<'_>, index: usize) -> Value {
    use rusqlite::types::ValueRef;
    match row.get_ref(index) {
        Ok(ValueRef::Null) | Err(_) => Value::Null,
        Ok(ValueRef::Integer(number)) => json!(number),
        Ok(ValueRef::Real(number)) => json!(number),
        Ok(ValueRef::Text(text)) => json!(String::from_utf8_lossy(text)),
        Ok(ValueRef::Blob(bytes)) => json!(String::from_utf8_lossy(bytes)),
    }
}

fn json_to_sql(value: &Value) -> rusqlite::types::Value {
    use rusqlite::types::Value as SqlValue;
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(flag) => SqlValue::Integer(i64::from(*flag)),
        Value::Number(number) => number
            .as_i64()
            .map(SqlValue::Integer)
            .or_else(|| number.as_f64().map(SqlValue::Real))
            .unwrap_or(SqlValue::Null),
        Value::String(text) => SqlValue::Text(text.clone()),
        other => SqlValue::Text(other.to_string()),
    }
}

/// 内容哈希：表与键**排序后**逐行入摘要，`exportedAt` 不参与。
///
/// ── 为什么凭据列要先归一成「明文摘要」（2026-12-11）────────────
/// `accounts.data` 是 `enc1:` 信封，每次加密都现生成随机 nonce —— 同一份明文
/// 在 A 机器封出来和 B 机器封出来**字节不同**，重封一次（换钥）字节又变一次。
/// 若哈希直接吃密文：
///   · 两台机器哪怕是同一批账号，哈希也永远不等 → 每轮都判定「远端有新内容」；
///   · 上传前换钥会让本机哈希变化 → 下一轮又「远端变了」。
/// 结果就是**无限打乒乓**，网盘上那份快照每轮被重写一次，而界面上只看到
/// 「已上传」反复出现，看不出异常。
///
/// 所以凭据列参与哈希时换成「明文摘要」：两台机器只要账号内容一样，摘要就
/// 一样；而摘要本身是 sha256，不泄露明文。解不开的行退化成对密文取摘要
/// （本机密钥被换过时那种坏状态，至少保持确定性）。
fn content_hash(
    tables: &BTreeMap<String, Vec<Map<String, Value>>>,
    kv: &BTreeMap<String, String>,
) -> String {
    // 只动需要换钥的那几张表，其余**直接借用**入摘要。
    //
    // 早先这里是 `tables.clone()` 再改：号池一轮要带 `account_limiter_events`
    // 7 万多行，整表深拷贝纯属白烧内存与时间（这份快照本身就有几十 MB）。
    // 换钥列只在 `accounts` 上，所以按「按需克隆」处理即可。
    let mut overrides: BTreeMap<&str, Vec<Map<String, Value>>> = BTreeMap::new();
    for (table, column) in SEALED_COLUMNS {
        let Some(rows) = tables.get(*table) else {
            continue;
        };
        if !rows.iter().any(|row| {
            row.get(*column)
                .and_then(Value::as_str)
                .is_some_and(crypto::is_envelope)
        }) {
            continue;
        }
        let mut replaced = rows.clone();
        for row in replaced.iter_mut() {
            let Some(text) = row.get(*column).and_then(Value::as_str) else {
                continue;
            };
            if !crypto::is_envelope(text) {
                continue;
            }
            let digest = crypto::open(text, crypto::SecretScope::Accounts)
                .map(|plain| sha256_hex(&plain))
                .unwrap_or_else(|_| sha256_hex(text.as_bytes()));
            row.insert((*column).to_string(), Value::String(digest));
        }
        overrides.insert(*table, replaced);
    }

    let mut merged = BTreeMap::new();
    for (name, rows) in tables {
        // 两个分支都返回 `Option`，靠 `let _ =` 统一成 `()`：`Some` 分支
        // 早先写成带分号的语句块（值被丢掉、类型是 `()`），`None` 分支是
        // 表达式（值是 `Option`），于是 `match` 两臂类型不一致 —— 编译期
        // `E0308`。写成同一个表达式形式最不容易再错。
        let _ = match overrides.remove(name.as_str()) {
            Some(replaced) => merged.insert(name.clone(), replaced),
            None => merged.insert(name.clone(), rows.clone()),
        };
    }
    let canonical = json!({ "tables": merged, "kv": kv });
    short_hash(canonical.to_string().as_bytes())
}

fn build_table_pack(db: &Db, id: &str, tables: &[&str]) -> Result<TablePack, String> {
    let kv_keys = table_kv_keys(id);
    let device = memory::store::device_id();
    let built = db
        .with(|conn| {
            let mut out = BTreeMap::new();
            for table in tables {
                out.insert((*table).to_string(), read_table(conn, table)?);
            }
            let mut kv = BTreeMap::new();
            for key in kv_keys {
                if let Some(value) = crate::server::core::cloud_sync::snapshot::kv_value(conn, key) {
                    kv.insert((*key).to_string(), value);
                }
            }
            let hash = content_hash(&out, &kv);
            Ok::<_, String>(TablePack {
                format: TABLE_FORMAT.to_string(),
                version: TABLE_VERSION,
                exported_at: logging::now_ms(),
                device: device.clone(),
                hash,
                tables: out,
                kv,
                // 这里只是初值：真正上传前若换钥成功会被置 true（见 `run_tables`）。
                // 保持 false 表示「这份包里的凭据还没换钥」，宁可在下行端把它
                // 当旧包处理，也不要谎报「已换钥」。
                sealed: false,
            })
        })
        .ok_or_else(|| "数据库连接不可用，无法生成同步快照".to_string())?;
    built
}

/// 一张表该怎么「合并」而不是「替换」。
///
/// ── 为什么不能对所有表都整表 DELETE + INSERT ──────────────────
/// 这个错误的代价在 `request_daily` 上最明显：它的主键是 `date`，语义是「一天
/// 一行、两台机器各自记自己那天跑过多少」。整表替换意味着**后同步的那台把对方
/// 那几天全删掉** —— 两台机器各用了一周，同步一次只剩最后一次同步方的那几天，
/// 而且界面上看不出任何异常（报表只是少了几天数据）。
///
/// 所以按主键分两种处理：
///   · `Keyed`：按主键合并，本机独有的行保留、远端独有的行插入、同键**整行取胜者**；
///   · `Replace`：整表替换。只有「这台机器的状态就是全部真相」的表才适用
///     （`accounts`：账号列表是用户在某台机器上维护的一份配置，合并两个列表
///     会造出重复账号）。
///
/// 号池的三张表都属于 `Replace` —— 它们必须作为**一个整体**换，混着合并会得到
/// 「账号是 A 机器的、限流事件是 B 机器的」这种自相矛盾的状态。
///
/// ── 为什么是「整行取胜者」而不是「逐列取大」或「求和」 ──────────
/// 求和看起来最符合「两台机器各跑了一半」，但它**不幂等**：合并结果会被当成
/// 本机内容再上传回去，对方下一轮又和自己的行求和，于是同一份用量每同步一轮
/// 就翻一倍，界面上完全看不出异常（数字只是「越来越大」）。
///
/// 逐列取大会得到「requests 是 A 机器的、modelTokens 是 B 机器的」这种拼起来
/// 的行 —— `request_daily` 的三个维度列是各自独立的 JSON 数组，拼出来的组合
/// 在现实里从未存在过，报表按它算出来的分布是错的。
///
/// 所以同键冲突时整行选一个赢家：`rank` 列数值大的赢（用量取 `requests`、
/// 余额记录取 `updated_at`，都是「谁多跑了 / 谁更晚查过」的代理）；`rank`
/// 相等时按整行 JSON 字典序取大 —— 必须有这条确定性 tie-break，否则两台机器
/// 都「保留本机」，各自上传、各自再拉回来，永远收敛不到同一份内容。
fn table_mode(table: &str) -> TableMode {
    match table {
        // 按天聚合的统计：两台机器各记各的天，合并才是对的
        "request_daily" => TableMode::Keyed {
            keys: &["date"],
            rank: "requests",
        },
        // 每账号一条余额记录：主键是 `account_id`（不是 `id`），取更晚查过的那份
        "account_usage_records" => TableMode::Keyed {
            keys: &["account_id"],
            rank: "updated_at",
        },
        // 号池三表必须整体换（理由见上）
        _ => TableMode::Replace,
    }
}

enum TableMode {
    /// 按给定主键合并，本机独有的行保留；同键按 `rank` 列选整行赢家
    Keyed {
        keys: &'static [&'static str],
        rank: &'static str,
    },
    /// 整表替换
    Replace,
}

fn apply_table_pack(
    db: &Db,
    pack: &TablePack,
    tables: &[&str],
    id: &str,
) -> Result<usize, String> {
    let kv_keys = table_kv_keys(id);
    let applied = db
        .with_mut(|conn| {
            let tx = conn
                .transaction()
                .map_err(|error| format!("开启同步事务失败：{error}"))?;
            let mut rows = 0usize;
            for table in tables {
                let Some(remote) = pack.tables.get(*table) else {
                    // 快照里没有这张表 = 远端那一版还没有这个概念，跳过（不清空本机）
                    continue;
                };
                let columns = table_columns(&tx, table)?;
                if columns.is_empty() {
                    continue;
                }
                match table_mode(table) {
                    TableMode::Replace => {
                        // ── 空数组不是「没有账号」，是「不知道」──────────────
                        // 2026-12-10 事故：一台机器读到 accounts 为空的远端包，这里
                        // 照单执行 `DELETE FROM accounts`，本机 13 个账号一条不剩，
                        // 而界面上只显示「同步成功」。
                        //
                        // 只挡「远端空 + 本机非空」这一种组合：
                        //   · 本机也空 → 无事可做，照常放行（新机器首次同步）；
                        //   · 远端非空 → 正常整表替换。
                        // 真想清空账号并同步出去，走的是**上行**：上行不带这个判据，
                        // 所以「本机删完再同步」这条路没有被堵死。
                        if *table == "accounts" {
                            let local: i64 = tx
                                .query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))
                                .unwrap_or(0);
                            if remote.is_empty() && local > 0 {
                                return Err(format!(
                                    "远端账号列表为空，已拒绝应用（本机有 {local} 个账号）。\
                                     这通常是另一台机器的快照不完整，或同步目录指向了错误的位置。\
                                     请确认「WebDAV 同步」页里这个模块的目录名，再重试。"
                                ));
                            }
                        }
                        tx.execute(&format!("DELETE FROM {}", quote(table)), [])
                            .map_err(|error| format!("清空 {table} 失败：{error}"))?;
                        rows += insert_rows(&tx, table, remote, &columns)?;
                    }
                    TableMode::Keyed { keys, rank } => {
                        // 主键列必须真的存在：远端包来自别的版本时列名可能对不上，
                        // 那时退回整表替换反而是错的（会删掉本机独有的行），
                        // 所以宁可跳过这张表并在日志里留一条。
                        let keys_ok = keys.iter().all(|key| columns.iter().any(|c| c == key));
                        if !keys_ok {
                            logging::log(
                                "[SyncModule]",
                                &format!("⚠️ {table} 缺少主键列 {keys:?}，本轮跳过这张表"),
                            );
                            continue;
                        }
                        rows += merge_rows(&tx, table, remote, &columns, keys, rank)?;
                    }
                }
            }
            for key in kv_keys {
                let Some(value) = pack.kv.get(*key) else {
                    continue;
                };
                tx.execute(
                    "INSERT INTO kv (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    rusqlite::params![key, value],
                )
                .map_err(|error| format!("写入配置项 {key} 失败：{error}"))?;
            }
            tx.commit()
                .map_err(|error| format!("提交同步事务失败：{error}"))?;
            Ok::<_, String>(rows)
        })
        .ok_or_else(|| "数据库连接不可用，无法应用同步快照".to_string())?;
    let rows = applied?;
    // 账号表被整表替换过，内存里的账号快照必须作废，否则选路还在用旧列表
    db.invalidate_accounts();
    if id == "pool" {
        crate::server::config::reload();
    }
    Ok(rows)
}

/// 应用远端快照**之前**，把本机这几张表原样存一份到 `{config_dir}/backups/`。
///
/// ── 为什么这条通道也需要 ────────────────────────────────────
/// 云同步那条路早就有 `safety_backup`（应用前写 `backups/cloud-sync-*.json`），
/// 号池模块这条没有 —— 而它的 `Replace` 语义同样是「先 `DELETE` 全表再插入」，
/// 破坏性一样。2026-12-10 账号被清空时，用户手上没有任何可回滚的副本。
///
/// 失败**不阻断**同步：磁盘满 / 权限不足时，正确的行为是照常同步并留下一条
/// 日志，而不是让「同步」这个功能整体不可用。备份是兜底，不是前置条件。
fn backup_tables(id: &str, tables: &[&str], db: &Db) {
    let dir = crate::paths::config_dir().join("backups");
    if let Err(error) = std::fs::create_dir_all(&dir) {
        logging::log("[SyncModule]", &format!("⚠️ 创建备份目录失败：{error}"));
        return;
    }
    let read = db.with(|conn| {
        let mut out = BTreeMap::new();
        for table in tables {
            out.insert((*table).to_string(), read_table(conn, table)?);
        }
        Ok::<_, String>(out)
    });
    let Some(Ok(read)) = read else {
        logging::log("[SyncModule]", "⚠️ 读取本机数据失败，本轮未做应用前备份");
        return;
    };
    let payload = json!({
        "module": id,
        "exportedAt": logging::now_ms(),
        "tables": read,
    });
    let Ok(bytes) = serde_json::to_vec(&payload) else {
        logging::log("[SyncModule]", "⚠️ 序列化应用前备份失败");
        return;
    };
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let name = format!("sync-module-{id}-{stamp}.json");
    let target = dir.join(&name);
    // 先写临时文件再改名：中途失败不会留下半份 JSON 被当成可用备份
    let tmp = target.with_extension("json.tmp");
    if let Err(error) = std::fs::write(&tmp, &bytes) {
        logging::log("[SyncModule]", &format!("⚠️ 写入应用前备份失败：{error}"));
        return;
    }
    if let Err(error) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        logging::log("[SyncModule]", &format!("⚠️ 保存应用前备份失败：{error}"));
        return;
    }
    prune_backups(&dir, id);
    logging::log(
        "[SyncModule]",
        &format!("应用前已备份本机数据：backups/{name}"),
    );
}

/// 只留最近 [`BACKUPS_KEPT`] 份同模块备份。
///
/// 文件名带 `%Y%m%d-%H%M%S`，字典序即时间序，不必解析时间戳。号池表 23 MB
/// 一份，不留上限会把用户盘写满 —— 那比没有备份更糟。
const BACKUPS_KEPT: usize = 10;

fn prune_backups(dir: &std::path::Path, id: &str) {
    let prefix = format!("sync-module-{id}-");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<std::path::PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".json"))
        })
        .collect();
    if files.len() <= BACKUPS_KEPT {
        return;
    }
    files.sort();
    // 先算要删几份再 `into_iter()`：反过来写会让 `files` 在算出这个数之前
    // 就被 move 掉（use of moved value）。
    let excess = files.len() - BACKUPS_KEPT;
    for path in files.into_iter().take(excess) {
        let _ = std::fs::remove_file(path);
    }
}

/// 整表替换用的插入：`DELETE` 之后把远端行逐条塞进去。
///
/// 只写**本机表里真实存在的列**（`columns` 来自 `PRAGMA table_info`）：远端包可能
/// 来自更新的版本、多出几列，`INSERT` 带上不存在的列会整条失败并让事务回滚，
/// 于是「同步成功」但一行都没进来。多出来的列直接丢弃 —— 本机这一版没有它，
/// 存进来也没有任何读方。
fn insert_rows(
    tx: &rusqlite::Transaction<'_>,
    table: &str,
    rows: &[Map<String, Value>],
    columns: &[String],
) -> Result<usize, String> {
    if rows.is_empty() {
        return Ok(0);
    }
    let list = columns.iter().map(|c| quote(c)).collect::<Vec<_>>().join(", ");
    let holders = (1..=columns.len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("INSERT INTO {} ({list}) VALUES ({holders})", quote(table));
    let mut stmt = tx
        .prepare(&sql)
        .map_err(|error| format!("准备写入 {table} 失败：{error}"))?;
    let mut written = 0usize;
    for row in rows {
        let values = columns
            .iter()
            .map(|column| json_to_sql(row.get(column).unwrap_or(&Value::Null)))
            .collect::<Vec<_>>();
        stmt.execute(rusqlite::params_from_iter(values.iter()))
            .map_err(|error| format!("写入 {table} 失败：{error}"))?;
        written += 1;
    }
    Ok(written)
}

/// 按主键合并：本机独有的行不动、远端独有的行插入、同键整行选一个赢家。
///
/// 返回**真正写入的行数**（远端行里赢过本机那些），不是远端总行数 —— 界面上
/// 「下行 N 行」要能对上「这台机器的数据确实变了 N 行」，否则每轮都显示
/// 「下行 365 行」而实际什么都没改，用户会以为同步在空转。
fn merge_rows(
    tx: &rusqlite::Transaction<'_>,
    table: &str,
    rows: &[Map<String, Value>],
    columns: &[String],
    keys: &[&str],
    rank: &str,
) -> Result<usize, String> {
    if rows.is_empty() {
        return Ok(0);
    }
    let key_list = keys.iter().map(|key| quote(key)).collect::<Vec<_>>().join(", ");
    let where_clause = keys
        .iter()
        .enumerate()
        .map(|(index, key)| format!("{} = ?{}", quote(key), index + 1))
        .collect::<Vec<_>>()
        .join(" AND ");
    let list = columns.iter().map(|c| quote(c)).collect::<Vec<_>>().join(", ");
    let select_sql = format!(
        "SELECT {list} FROM {} WHERE {where_clause}",
        quote(table)
    );
    let holders = (1..=columns.len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(", ");
    // 冲突时整行覆盖：`Keyed` 的语义就是「这个主键的真相换成了远端那一份」，
    // 用 `DO UPDATE SET` 逐列写（不能用 `REPLACE INTO` —— 那会先删后插，
    // 触发外键级联与 rowid 变化）。
    let assignments = columns
        .iter()
        .map(|column| format!("{} = excluded.{}", quote(column), quote(column)))
        .collect::<Vec<_>>()
        .join(", ");
    let upsert_sql = format!(
        "INSERT INTO {} ({list}) VALUES ({holders})
         ON CONFLICT({key_list}) DO UPDATE SET {assignments}",
        quote(table)
    );

    let mut written = 0usize;
    // 两个语句都提到循环外：`request_daily` 一年就是 365 行，每行重新编译两次
    // SQL 纯属浪费（SQLite 的 prepare 要解析 + 规划）。
    let mut select_stmt = tx
        .prepare(&select_sql)
        .map_err(|error| format!("准备读取 {table} 失败：{error}"))?;
    let mut upsert_stmt = tx
        .prepare(&upsert_sql)
        .map_err(|error| format!("准备写入 {table} 失败：{error}"))?;

    for row in rows {
        let key_values = keys
            .iter()
            .map(|key| json_to_sql(row.get(*key).unwrap_or(&Value::Null)))
            .collect::<Vec<_>>();
        // 主键里有 NULL 的行不能进 `ON CONFLICT`（NULL 不等于 NULL，永远不冲突，
        // 每次都插一条新的 → 越同步越多）。这种行只能是远端数据坏了，跳过并记账。
        if key_values
            .iter()
            .any(|value| matches!(value, rusqlite::types::Value::Null))
        {
            logging::log(
                "[SyncModule]",
                &format!("⚠️ {table} 有一行主键为 NULL，已跳过（远端数据异常）"),
            );
            continue;
        }

        // `Rows` 借用了 `select_stmt`，必须在这个块里用完就丢 —— 否则它活到
        // `upsert_stmt.execute(...)` 之后，两个 `&mut` 借用会在同一作用域重叠
        // （两者都是 `tx` 上的语句，编译器不接受）。
        let existing: Option<Map<String, Value>> = {
            let mut mapped = select_stmt
                .query_map(rusqlite::params_from_iter(key_values.iter()), |sql_row| {
                    let mut out = Map::new();
                    for (index, column) in columns.iter().enumerate() {
                        out.insert(column.clone(), sql_to_json(sql_row, index));
                    }
                    Ok(out)
                })
                .map_err(|error| format!("读取 {table} 失败：{error}"))?;
            match mapped.next() {
                Some(item) => Some(item.map_err(|error| format!("读取 {table} 失败：{error}"))?),
                None => None,
            }
        };

        let take_remote = match &existing {
            None => true,
            Some(local) => remote_wins(row, local, rank),
        };
        if !take_remote {
            continue;
        }
        let values = columns
            .iter()
            .map(|column| json_to_sql(row.get(column).unwrap_or(&Value::Null)))
            .collect::<Vec<_>>();
        upsert_stmt
            .execute(rusqlite::params_from_iter(values.iter()))
            .map_err(|error| format!("写入 {table} 失败：{error}"))?;
        written += 1;
    }
    Ok(written)
}

/// 同主键冲突时谁赢：`rank` 列大的赢，相等时按整行 JSON 字典序取大。
///
/// tie-break 必须是**确定性且对称**的 —— 两台机器对同一对行必须得出同一个结论。
/// 「保留本机」看着更安全，但它不对称：A 保留自己的、B 也保留自己的，各自上传
/// 之后下一轮又都判「本机更新」，内容哈希永远收敛不到一起，同步变成无限往返。
fn remote_wins(remote: &Map<String, Value>, local: &Map<String, Value>, rank: &str) -> bool {
    let remote_rank = rank_value(remote.get(rank));
    let local_rank = rank_value(local.get(rank));
    if remote_rank != local_rank {
        return remote_rank > local_rank;
    }
    // 整行规范化后比字典序：`Map` 是 BTreeMap 语义（serde_json 默认按 key 排序），
    // 所以两边序列化结果对同一份内容逐字相同。
    Value::Object(remote.clone()).to_string() > Value::Object(local.clone()).to_string()
}

fn rank_value(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0),
        Some(Value::String(text)) => text.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn run_tables(id: &str, label: &str, tables: &[&'static str], db: &Db) -> Result<Value, String> {
    let endpoint = endpoint()?;
    let root_name = sync_roots::root_of(id);
    ensure_module_dir(&endpoint, &root_name)?;
    let file_url = format!("{}snapshot.json", module_dir_url(&endpoint, &root_name)?);

    let previous = state_of(id);
    // 上一轮「已经应用过的那份远端内容」的哈希。
    //
    // ── 为什么用哈希而不是 `exportedAt` 比较 ────────────────────
    // 早先这里存 `appliedAt`（远端包的 `exportedAt`），判据是
    // `pack.exported_at > applied_at`。它依赖两台机器的**时钟一致**：
    // 本机时钟快 10 分钟时，远端刚传的包 `exportedAt` 反而「更旧」→ 永远
    // 不应用，而两台机器的界面都显示「同步成功」。这种错没有任何报错，
    // 排查时也只会看到「明明是新的却拉不下来」。
    //
    // 内容哈希是时钟无关的：远端内容和上次应用的那份不一样就该应用。
    // 本机上传后把 `appliedHash` 写成自己刚传的哈希，于是下一轮拉到自己的包
    // 时 `pack.hash == applied_hash` → 不会自己覆盖自己。
    let applied_hash = previous
        .get("appliedHash")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut pulled = 0usize;
    let mut remote_hash = String::new();
    // 远端是否存在**可用的**快照（不是「读到了字节」，也不是「hash 非空」）。
    // 只用它判上行，不要拿 `remote_hash.is_empty()` 代替：格式不认识、解析失败
    // 时 hash 也是空，但那两种情况下重新上传是本该做的事（把远端修好），
    // 不该被下面那道闸拦成「目录改错了」。
    let mut remote_usable = false;

    // ── 目录变更检测 ────────────────────────────────────────────
    // 「立即同步」只认当前配置的那个目录。目录名一改，这台机器就会在一条
    // **新的**路径下另起一份数据，而两台机器的界面都显示「同步成功」——
    // 这种静默分叉比报错难查得多。2026-12-10：一台用 `agent2api-pool`、
    // 另一台用 `agent2api/agent2api-pool`，各自都绿，数据却在两条平行线上。
    let previous_root = previous
        .get("result")
        .and_then(|result| result.get("root"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let root_changed = !previous_root.is_empty() && previous_root != root_name;
    if root_changed {
        logging::log(
            "[SyncModule]",
            &format!(
                "⚠️ {label} 的同步目录从「{previous_root}」变成了「{root_name}」：\
                 这是另一条路径，不会与旧目录里的数据合并"
            ),
        );
    }

    // ── 下行：只在远端内容真的变了时应用 ──
    // 两层 `?`：外层是 `block_on` 自己的「等不到 future」，内层是 WebDAV 的
    // 错误。`block_on` 返回 `Result<F::Output, String>`，而 `get_bytes` 的
    // `F::Output` 本身就是 `Result<Option<Vec<u8>>, String>` —— 只解一层拿到
    // 的是那个内层 `Result`，不是 `Option`。
    if let Some(bytes) = block_on(webdav::get_bytes(&file_url, &endpoint.auth, MAX_TABLE_BYTES, ""))?? {
        match serde_json::from_slice::<TablePack>(&bytes) {
            Ok(mut pack) if pack.format == TABLE_FORMAT && pack.version == TABLE_VERSION => {
                remote_usable = true;
                remote_hash = pack.hash.clone();
                if !pack.hash.is_empty() && pack.hash != applied_hash {
                    // ── 换钥回本机：必须在应用**之前** ────────────────
                    // 远端那份 `accounts.data` 是用传输钥（WebDAV 凭据派生）封的，
                    // 直接写进库的话本机永远解不开 —— 那正是「同步成功、账号页
                    // 空的」的成因。这里先解成明文、再用本机 `account.key` 重封，
                    // 库里存的就始终是本机钥的密文。
                    //
                    // 失败时**整轮中止**（`?`）而不是跳过这一列：带着一批解不开的
                    // 行去 `DELETE FROM accounts` + 重新插入，等于把本机原本能用的
                    // 账号换成一批坏密文 —— 比不同步严重得多。
                    if has_sealed_column(&pack) {
                        if !pack.sealed {
                            // 旧包：凭据是上传方那台机器的 `account.key` 封的，
                            // 这台机器无论如何都解不开。**必须明说**，不能让它
                            // 走到 `apply_table_pack` 变成「同步成功但 0 个账号」。
                            //
                            // 文案压成一句能照着做的：界面上 `lastError` 是
                            // 单行截断显示（完整句子在 title 里），三行长文
                            // 只会被切成看不出重点的前半句。
                            return Err(format!(
                                "远端账号快照是旧格式（由 {} 生成），账号凭证用那台机器的密钥加密、本机解不开。\
                                 请把那台机器升级到本版本后点一次「号池管家」同步，它会用共用的 WebDAV 凭据重新加密。\
                                 本轮已停止应用，本机账号未改动。",
                                if pack.device.is_empty() { "另一台机器" } else { &pack.device }
                            ));
                        }
                        if let Some(key) = transport_key() {
                            let rewrapped = reseal_for_local(&mut pack, &key)?;
                            if rewrapped > 0 {
                                logging::log(
                                    "[SyncModule]",
                                    &format!("{label} 已用本机密钥重新封装 {rewrapped} 条账号凭证"),
                                );
                            }
                        }
                    }
                    // 替换是破坏性的：先把本机这几张表留一份（失败不阻断）
                    backup_tables(id, tables, db);
                    pulled = apply_table_pack(db, &pack, tables, id)?;
                    let mut patch = Map::new();
                    patch.insert("appliedHash".to_string(), json!(pack.hash));
                    patch.insert("appliedAt".to_string(), json!(pack.exported_at));
                    patch.insert("pulledAt".to_string(), json!(logging::now_ms()));
                    patch.insert("from".to_string(), json!(pack.device));
                    merge_state(id, patch);
                }
            }
            Ok(_) => {
                logging::log(
                    "[SyncModule]",
                    &format!("⚠️ {label} 远端快照格式不认识，本轮跳过下行"),
                );
            }
            Err(error) => {
                logging::log(
                    "[SyncModule]",
                    &format!("⚠️ {label} 远端快照解析失败：{error}"),
                );
            }
        }
    }

    // ── 同一个目录下，远端快照突然不见了 → 停止上传 ──────────────
    // 本机 `appliedHash` 非空 = 以前在这条路径上成功同步过。现在**同一条路径**
    // 上却读不到可用的包，只可能是包被人删了、或者被别的工具覆盖成了不认识
    // 的格式。
    //
    // 这时照旧上传会把「远端没有」当成「远端空」直接补一份上去，把「两边
    // 都有数据、只是远端丢了」悄悄变成「以本机为准」—— 没有报错，看不出来。
    //
    // 只在这个「目录没变」的前提下拦。目录**变了**是用户主动改的（改回旧目录
    // 才是他要的），此时不拦上传、只把变化写进同步日志与返回值里让他看见：
    // 拦下来他也只有「改回去」一条路，不如把事实说清楚。
    if !remote_usable && !applied_hash.is_empty() && !root_changed {
        return Err(format!(
            "远端「{root_name}」下没有找到可用的快照，但本机记录显示此前在这个目录同步成功过。\
             已停止上传，避免把远端的一次误删当成「远端是空的」而覆盖掉别的机器的数据。\
             请到网盘确认该目录下的快照文件是否还在；确实要以此处为准重新上传时，\
             先把本机的同步记录清掉再试。"
        ));
    }

    // ── 上行：内容没变就不传（否则两台机器互相「远端更新了」无限打乒乓）──
    let mut local = build_table_pack(db, id, tables)?;
    // 换钥必须在上传**之前**做，且 `hash` 不动：它已经在 `build_table_pack`
    // 里按明文摘要算好了（见 `content_hash`），与密文无关，所以重封不影响
    // 「内容变没变」的判据，也不会引发乒乓。
    let mut resealed = 0usize;
    let mut reseal_failed = 0usize;
    if let Some(key) = transport_key() {
        let (done, failed) = reseal_for_upload(&mut local, &key);
        resealed = done;
        reseal_failed = failed;
        // 只要这份包里确实有凭据列、且全部换钥成功（或本来就没有凭据列），
        // 就标记成「已换钥」。`failed > 0` 时**不标记**：那种包的凭据是
        // 半新半旧的混合态，下行端应当把它当旧包对待（拒绝应用并说明），
        // 而不是自信地宣称「能解开」。
        local.sealed = reseal_failed == 0 && has_sealed_column(&local);
    } else if local.tables.values().any(|rows| !rows.is_empty()) && id == "pool" {
        // 没有 WebDAV 凭据时 `endpoint()` 早就报错了，这里只是兜底：
        // 真有这条路径说明凭据在中途被清掉，宁可如实说「没换钥」。
        logging::log(
            "[SyncModule]",
            &format!("⚠️ {label} 缺少 WebDAV 凭据，本轮未对账号凭证换钥"),
        );
    }
    if resealed > 0 {
        logging::log(
            "[SyncModule]",
            &format!("{label} 上传前已用 WebDAV 凭据派生的密钥重新封装 {resealed} 条账号凭证"),
        );
    }
    if reseal_failed > 0 {
        logging::log(
            "[SyncModule]",
            &format!(
                "⚠️ {label} 有 {reseal_failed} 条账号凭证无法用本机密钥解开（account.key 可能被换过），已原样上传"
            ),
        );
    }
    let mut uploaded = false;
    let mut bytes_len = 0usize;
    if local.hash != remote_hash {
        let body = serde_json::to_vec_pretty(&local).map_err(|error| format!("序列化失败：{error}"))?;
        bytes_len = body.len();
        block_on(webdav::put_bytes(&file_url, &endpoint.auth, body, "application/json", ""))??;
        uploaded = true;
    }

    let mut counts = Map::new();
    for (table, rows) in &local.tables {
        counts.insert(table.clone(), json!(rows.len()));
    }
    let result = json!({
        "pulled": pulled,
        "uploaded": uploaded,
        "bytes": bytes_len,
        "rows": counts,
        "root": root_name,
        // 目录换过就写进去：界面据此提示「这是另一条路径，旧目录里的数据
        // 不会被合并进来」。只写日志等于没写 —— 用户看不到日志。
        "rootChangedFrom": if root_changed {
            json!(previous_root)
        } else {
            Value::Null
        },
    });
    let mut patch = Map::new();
    patch.insert("lastAt".to_string(), json!(logging::now_ms()));
    patch.insert("result".to_string(), result.clone());
    // 上传后把自己刚传的哈希记成「已应用」：下一轮拉到自己的包时不会误判成
    // 「远端有新内容」再覆盖一遍本机（那是多余的整表 DELETE + INSERT）。
    //
    // 没上传时也要记：这一轮的远端内容已经与本地一致（哈希相等），记下来
    // 之后下一轮直接跳过下行。不记的话，只要远端哈希非空、`appliedHash`
    // 为空，每一轮都会把同样的内容重新应用一次。
    if uploaded {
        patch.insert("appliedHash".to_string(), json!(local.hash));
        patch.insert("appliedAt".to_string(), json!(local.exported_at));
    } else if !remote_hash.is_empty() {
        patch.insert("appliedHash".to_string(), json!(remote_hash));
    }
    // 本轮跑通了，上一次的失败原因不再成立（见 `clear_error`）。
    clear_error(&mut patch);
    merge_state(id, patch);
    logging::log(
        "[SyncModule]",
        &format!(
            "{label} 同步完成：下行 {pulled} 行 / {}",
            if uploaded {
                format!("上传 {bytes_len} 字节")
            } else {
                "内容无变化，未上传".to_string()
            }
        ),
    );
    // 共用流水：与目录树通道同一种粒度（一次同步一条）。`action` 记 `pull` 还是
    // `push` 取决于这一轮实际做了什么 —— 只下行没上传时记 `pull`，否则记 `push`，
    // 否则日志里全是 `push`、看不出「这一轮只是把远端拉下来了」。
    index::global().sync_log_add_module(
        id,
        &memory::store::device_id(),
        if uploaded { "push" } else { "pull" },
        &format!(
            "下行 {pulled} 行 / {}",
            if uploaded {
                format!("上传 {bytes_len} 字节")
            } else {
                "内容无变化，未上传".to_string()
            }
        ),
        true,
    );
    Ok(json!({ "status": "done", "result": result }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(hash: &str) -> PackEntry {
        PackEntry {
            hash: hash.to_string(),
            size: 1,
        }
    }

    /// 多层目录必须拼成**真的两层**，而不是一个名字里带 `%2F` 的目录。
    ///
    /// 2026-12-10 分叉的直接原因就在这里：`url` crate 的
    /// `path_segments_mut().push()` 会把 `/` 编码成 `%2F`，整串 push 进去就只剩
    /// 一段。而记忆中枢那条链路用 `format!` 字符串拼接，是真两层。同一个配置值
    /// `agent2api/agent2api-pool` 于是指向两个不同位置 —— 两台机器各自都「同步
    /// 成功」，数据却在两条平行线上，最后一台把另一台的 13 个账号清空了。
    ///
    /// 这条测试锁住「切段之后拼出来的 URL 是两层」这个前提：断言里必须出现
    /// `/agent2api/agent2api-pool`，且**不能**出现 `%2F`。
    #[test]
    fn module_dir_url_keeps_nested_layers() {
        let endpoint = Endpoint {
            base_url: "https://dav.example.com/dav".to_string(),
            auth: None,
        };
        let url = module_dir_url(&endpoint, "agent2api/agent2api-pool").expect("拼 URL 不该失败");
        assert_eq!(url, "https://dav.example.com/dav/agent2api/agent2api-pool/");
        assert!(
            !url.contains("%2F"),
            "斜杠被编码成了 %2F，说明还在把整串当一段：{url}"
        );

        // 单层必须和以前一样（不能因为改成切段就把单层拼坏）
        let single = module_dir_url(&endpoint, "agent2api-pool").expect("拼 URL 不该失败");
        assert_eq!(single, "https://dav.example.com/dav/agent2api-pool/");
    }

    /// 三层也必须能拼（`segments_of` 是通用的，不该只支持两层）。
    #[test]
    fn module_dir_url_supports_three_layers() {
        let endpoint = Endpoint {
            base_url: "https://dav.example.com/dav".to_string(),
            auth: None,
        };
        let url = module_dir_url(&endpoint, "a/b/c").expect("拼 URL 不该失败");
        assert_eq!(url, "https://dav.example.com/dav/a/b/c/");
    }

    /// 切段函数必须与 `sync_roots::segments_of` 同源 —— 两条链路一个口径。
    #[test]
    fn root_segments_delegates_to_sync_roots() {
        assert_eq!(root_segments("agent2api/agent2api-pool"), sync_roots::segments_of("agent2api/agent2api-pool"));
        assert_eq!(root_segments("x"), vec!["x".to_string()]);
    }

    /// 换钥往返：本机钥封 → 传输钥封 → 本机钥封，明文必须一字不差。
    ///
    /// 这是「账号能跨机器看见」的全部依据：只要这条不成立，另一台机器拿到的
    /// 就是一批解不开的密文，而界面上只会显示「同步成功」+「暂无账号」。
    #[test]
    fn reseal_round_trip_preserves_plaintext() {
        // `reseal_for_upload` 走的是真实 `account.key`，所以本机钥必须能在
        // 隔离环境里固定下来（与 `crypto_tests` 同一套做法：环境变量兜底）。
        crate::test_support::isolated(
            concat!(module_path!(), "::reseal_round_trip_preserves_plaintext"),
            || {
                let local_key = [3u8; 32];
                std::env::set_var("AGENT2API_ACCOUNT_KEY", "03".repeat(32));
                let transport =
                    crate::server::core::cloud_sync::keyfile::derive_transport_key("u@example.com", "p@ss");
                let plain = br#"{"id":"a1","uid":"873984","accessToken":"tok"}"#;
                // 本机钥封（等价于库里那一行）
                let local_sealed = crypto::seal_with_key(plain, &local_key).expect("本机封");
                let mut tables = BTreeMap::new();
                let mut row = Map::new();
                row.insert("data".to_string(), json!(local_sealed));
                tables.insert("accounts".to_string(), vec![row]);
                let mut pack = TablePack {
                    format: TABLE_FORMAT.to_string(),
                    version: TABLE_VERSION,
                    exported_at: 0,
                    device: "self".to_string(),
                    hash: String::new(),
                    tables,
                    kv: BTreeMap::new(),
                    sealed: false,
                };

                // 上行：必须换封成传输钥
                let (done, failed) = reseal_for_upload(&mut pack, &transport);
                assert_eq!((done, failed), (1, 0), "上行换钥必须成功且无失败");
                let uploaded = pack.tables["accounts"][0]["data"].as_str().unwrap().to_string();
                assert_ne!(uploaded, local_sealed, "上行后密文必须已经换过钥");
                // 传输钥能直接解开它（这就是另一台机器看到的东西）
                let by_transport = crypto::open_with_key(&uploaded, &transport).expect("传输钥可解");
                assert_eq!(by_transport, plain, "换钥不能改动明文");

                // 下行：换成「本机钥」，也就是这台机器自己的 key
                let rewrapped = reseal_for_local(&mut pack, &transport).expect("下行换钥");
                assert_eq!(rewrapped, 1, "下行必须重封一条");
                let back = pack.tables["accounts"][0]["data"].as_str().unwrap().to_string();
                let by_local = crypto::open_with_key(&back, &local_key).expect("本机钥必须能解");
                assert_eq!(by_local, plain, "往返之后明文必须一致");
            },
        );
    }

    /// 口令不一致的解不开，而且必须报错（不能静默返回 0 条）。
    #[test]
    fn reseal_for_local_rejects_wrong_transport_key() {
        let key_a = crate::server::core::cloud_sync::keyfile::derive_transport_key("u", "password-a");
        let key_b = crate::server::core::cloud_sync::keyfile::derive_transport_key("u", "password-b");
        let sealed = crate::server::core::cloud_sync::keyfile::seal_with_derived(b"{\"id\":\"a1\"}", &key_a)
            .expect("封");
        let mut tables = BTreeMap::new();
        let mut row = Map::new();
        row.insert("data".to_string(), json!(sealed));
        tables.insert("accounts".to_string(), vec![row]);
        let mut pack = TablePack {
            format: TABLE_FORMAT.to_string(),
            version: TABLE_VERSION,
            exported_at: 0,
            device: "other".to_string(),
            hash: String::new(),
            tables,
            kv: BTreeMap::new(),
            sealed: true,
        };
        let error = reseal_for_local(&mut pack, &key_b).expect_err("不同口令必须解不开");
        assert!(error.contains("WebDAV"), "错误文案要指向 WebDAV 凭据：{error}");
    }

    /// 内容哈希不看密文字节：同一份明文分别用不同 nonce 封两次，哈希必须相同。
    ///
    /// 没有这条，换钥会让哈希每轮都变 → 两台机器永远判定「远端有新内容」→
    /// 网盘上的快照被无限重写。
    #[test]
    fn content_hash_ignores_ciphertext_nonce() {
        // 哈希走的是 `crypto::open(... SecretScope::Accounts)`，所以同样要固定
        // 本机钥，否则两次都会落到「解不开 → 对密文取摘要」那条兜底分支，
        // 断言就变成了在测兜底行为，而不是在测「明文摘要稳定」。
        crate::test_support::isolated(
            concat!(module_path!(), "::content_hash_ignores_ciphertext_nonce"),
            || {
                std::env::set_var("AGENT2API_ACCOUNT_KEY", "05".repeat(32));
                let key = [5u8; 32];
                let plain = b"{\"id\":\"a1\",\"uid\":\"1\"}";
                let first = crypto::seal_with_key(plain, &key).expect("封一次");
                let second = crypto::seal_with_key(plain, &key).expect("封两次");
                assert_ne!(first, second, "两次加密的密文本来就该不同（随机 nonce）");

                let pack_of = |sealed: &str| {
                    let mut tables = BTreeMap::new();
                    let mut row = Map::new();
                    row.insert("data".to_string(), json!(sealed));
                    tables.insert("accounts".to_string(), vec![row]);
                    content_hash(&tables, &BTreeMap::new())
                };
                assert_eq!(
                    pack_of(&first),
                    pack_of(&second),
                    "同一明文的哈希必须稳定，否则同步会无限打乒乓"
                );
            },
        );
    }

    /// 2026-12-10 事故回归：远端 `accounts` 为空数组时，不许清空本机账号。
    ///
    /// 当时的真实过程：另一台机器在**另一条目录**下同步，读到一个账号为空的
    /// 远端包，`TableMode::Replace` 照单执行 `DELETE FROM accounts` —— 本机 13
    /// 个账号一条不剩，而界面只显示「同步成功」。空数组的语义是「不知道」，
    /// 不是「一台机器上什么都没有」。
    #[test]
    fn empty_remote_accounts_never_wipes_local() {
        let (db, _guard) = crate::server::db::test_temp::TempDb::open("sync-empty-accounts");
        db.with_mut(|conn| {
            conn.execute(
                "INSERT INTO accounts (id, provider, priority, enabled, added_at, data)
                 VALUES ('a1', 'raccoon', 0, 1, 1, '{}')",
                [],
            )
            .expect("塞一个本机账号");
        })
        .expect("数据库可用");

        let mut tables = BTreeMap::new();
        // 远端：账号表存在，但是空的
        tables.insert("accounts".to_string(), Vec::new());
        let pack = TablePack {
            format: TABLE_FORMAT.to_string(),
            version: TABLE_VERSION,
            exported_at: 1,
            device: "other-device".to_string(),
            hash: "deadbeef".to_string(),
            tables,
            kv: BTreeMap::new(),
            sealed: false,
        };

        let result = apply_table_pack(&db, &pack, &["accounts"], "pool");
        assert!(result.is_err(), "远端账号为空时必须拒绝应用，而不是清空本机");

        let left: i64 = db
            .with(|conn| conn.query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0)).unwrap_or(-1))
            .unwrap_or(-1);
        assert_eq!(left, 1, "本机账号必须原样还在");
        drop(db);
    }

    /// 反面：远端**非空**时照常替换（新机器首次同步、正常换机都靠这条路）。
    #[test]
    fn non_empty_remote_accounts_still_replace() {
        let (db, _guard) = crate::server::db::test_temp::TempDb::open("sync-replace-accounts");
        db.with_mut(|conn| {
            conn.execute(
                "INSERT INTO accounts (id, provider, priority, enabled, added_at, data)
                 VALUES ('old', 'raccoon', 0, 1, 1, '{}')",
                [],
            )
            .expect("塞一个本机账号");
        })
        .expect("数据库可用");

        let mut row = Map::new();
        row.insert("id".to_string(), json!("new"));
        row.insert("provider".to_string(), json!("raccoon"));
        row.insert("priority".to_string(), json!(0));
        row.insert("enabled".to_string(), json!(1));
        row.insert("added_at".to_string(), json!(2));
        row.insert("data".to_string(), json!("{}"));
        let mut tables = BTreeMap::new();
        tables.insert("accounts".to_string(), vec![row]);
        let pack = TablePack {
            format: TABLE_FORMAT.to_string(),
            version: TABLE_VERSION,
            exported_at: 1,
            device: "other-device".to_string(),
            hash: "feedface".to_string(),
            tables,
            kv: BTreeMap::new(),
            sealed: false,
        };

        let applied = apply_table_pack(&db, &pack, &["accounts"], "pool").expect("正常替换");
        assert_eq!(applied, 1);
        let ids: Vec<String> = db
            .with(|conn| {
                let mut stmt = conn.prepare("SELECT id FROM accounts").expect("准备查询");
                let rows = stmt
                    .query_map([], |row| row.get::<_, String>(0))
                    .expect("查询账号");
                rows.filter_map(std::result::Result::ok).collect::<Vec<_>>()
            })
            .unwrap_or_default();
        assert_eq!(ids, vec!["new".to_string()], "整表替换后只剩远端那条");
        drop(db);
    }

    #[test]
    fn tree_merge_takes_remote_only_change() {
        let mut base = BTreeMap::new();
        base.insert("a/SKILL.md".to_string(), "h1".to_string());
        let mut local = TreeIndex::new();
        local.insert("a/SKILL.md".to_string(), ("h1".to_string(), 1));
        let mut remote = BTreeMap::new();
        remote.insert("a/SKILL.md".to_string(), entry("h2"));
        let mut files = BTreeMap::new();
        files.insert("a/SKILL.md".to_string(), b"new".to_vec());
        let merged = merge_tree(&base, &local, &remote, &files);
        assert_eq!(merged.down.len(), 1);
        assert!(merged.conflicts.is_empty());
    }

    #[test]
    fn tree_merge_keeps_local_on_both_changed() {
        let mut base = BTreeMap::new();
        base.insert("a/SKILL.md".to_string(), "h1".to_string());
        let mut local = TreeIndex::new();
        local.insert("a/SKILL.md".to_string(), ("h2".to_string(), 1));
        let mut remote = BTreeMap::new();
        remote.insert("a/SKILL.md".to_string(), entry("h3"));
        let merged = merge_tree(&base, &local, &remote, &BTreeMap::new());
        assert_eq!(merged.conflicts.len(), 1);
        // 本机那份不能被覆盖
        assert!(merged.down.is_empty());
    }

    #[test]
    fn tree_merge_deletes_only_when_local_untouched() {
        let mut base = BTreeMap::new();
        base.insert("a/SKILL.md".to_string(), "h1".to_string());
        let mut local = TreeIndex::new();
        local.insert("a/SKILL.md".to_string(), ("h1".to_string(), 1));
        let merged = merge_tree(&base, &local, &BTreeMap::new(), &BTreeMap::new());
        assert_eq!(merged.delete, vec!["a/SKILL.md".to_string()]);

        // 本地改过、远端删了 → 不删本地，算冲突
        let mut local2 = TreeIndex::new();
        local2.insert("a/SKILL.md".to_string(), ("h9".to_string(), 1));
        let merged2 = merge_tree(&base, &local2, &BTreeMap::new(), &BTreeMap::new());
        assert!(merged2.delete.is_empty());
        assert_eq!(merged2.conflicts.len(), 1);
    }

    #[test]
    fn content_hash_ignores_exported_at() {
        let mut tables = BTreeMap::new();
        let mut row = Map::new();
        row.insert("id".to_string(), json!("a"));
        tables.insert("accounts".to_string(), vec![row]);
        let kv = BTreeMap::new();
        assert_eq!(content_hash(&tables, &kv), content_hash(&tables, &kv));
        // 同一份数据换个插入顺序也要得到同一个哈希（BTreeMap 已排序）
        let mut tables2 = BTreeMap::new();
        tables2.insert("accounts".to_string(), tables["accounts"].clone());
        assert_eq!(content_hash(&tables, &kv), content_hash(&tables2, &kv));
    }

    /// 下行判据必须是「内容哈希变了」，不能是「`exportedAt` 更大」。
    ///
    /// 反例：本机时钟比另一台快 10 分钟 → 远端刚传的包 `exportedAt` 比本机
    /// 记下的 `appliedAt` 小 → 永远不应用，而两边界面都显示「同步成功」。
    /// 这条测试把判据本身钉在哈希上（`run_tables` 里就一行比较，无法直接单测，
    /// 所以在这里用同样的比较形式复现一遍语义）。
    #[test]
    fn table_downlink_follows_hash_not_clock() {
        let mut tables = BTreeMap::new();
        tables.insert("accounts".to_string(), Vec::<Map<String, Value>>::new());
        let kv = BTreeMap::new();
        let local = content_hash(&tables, &kv);

        // 同样的内容、两个不同的时刻 → 哈希相同 → 不该触发下行
        let applied_hash = local.clone();
        assert_eq!(local, applied_hash);

        // 内容变了 → 哈希不同 → 必须触发下行，与时刻无关
        let mut changed = tables.clone();
        let mut row = Map::new();
        row.insert("id".to_string(), json!("new"));
        changed.insert("accounts".to_string(), vec![row]);
        assert_ne!(content_hash(&changed, &kv), applied_hash);
    }

    fn row(pairs: &[(&str, Value)]) -> Map<String, Value> {
        let mut out = Map::new();
        for (key, value) in pairs {
            out.insert((*key).to_string(), value.clone());
        }
        out
    }

    /// 同主键冲突：`rank` 大的赢。
    #[test]
    fn keyed_merge_prefers_higher_rank() {
        let local = row(&[("date", json!("2026-11-28")), ("requests", json!(10))]);
        let remote = row(&[("date", json!("2026-11-28")), ("requests", json!(30))]);
        assert!(remote_wins(&remote, &local, "requests"));
        assert!(!remote_wins(&local, &remote, "requests"));
    }

    /// `rank` 相等时必须**对称**收敛：两台机器对同一对行得出同一结论。
    ///
    /// 这是「同一天两台机器都跑过、requests 恰好一样多」的真实场景。如果这里
    /// 判成「保留本机」，A 与 B 会各自保留自己的行、各自上传，内容哈希永远
    /// 不一致 → 每轮同步都在传文件，却谁也看不到对方的内容。
    #[test]
    fn keyed_merge_tie_is_deterministic_and_symmetric() {
        let a = row(&[
            ("date", json!("2026-11-28")),
            ("requests", json!(5)),
            ("tokens", json!(100)),
        ]);
        let b = row(&[
            ("date", json!("2026-11-28")),
            ("requests", json!(5)),
            ("tokens", json!(900)),
        ]);
        // 一方赢、另一方必输，不存在「都赢」
        assert_ne!(remote_wins(&b, &a, "requests"), remote_wins(&a, &b, "requests"));
        // 同一对行反复比，结果稳定
        assert_eq!(remote_wins(&b, &a, "requests"), remote_wins(&b, &a, "requests"));
    }

    /// 整行取胜者：不能出现「requests 取 A 的、tokens 取 B 的」拼装行。
    #[test]
    fn keyed_merge_takes_whole_row_not_columns() {
        let local = row(&[
            ("date", json!("2026-11-28")),
            ("requests", json!(10)),
            ("tokens", json!(9999)),
        ]);
        let remote = row(&[
            ("date", json!("2026-11-28")),
            ("requests", json!(30)),
            ("tokens", json!(1)),
        ]);
        // 远端 requests 大 → 整行（含 tokens=1）都是远端的，不是取 local 的 9999
        assert!(remote_wins(&remote, &local, "requests"));
        assert!(!remote_wins(&local, &remote, "requests"));
    }

    /// 表模式必须与真实主键一致 —— 列名写错会让 `merge_rows` 整表跳过，
    /// 而且只在运行时打一行日志，编译期完全不报错。
    #[test]
    fn table_mode_matches_real_primary_keys() {
        match table_mode("request_daily") {
            TableMode::Keyed { keys, .. } => assert_eq!(keys, &["date"]),
            TableMode::Replace => panic!("request_daily 必须按主键合并"),
        }
        match table_mode("account_usage_records") {
            // 真实主键是 account_id，不是 id（见 schema V8_SCHEMA）
            TableMode::Keyed { keys, .. } => assert_eq!(keys, &["account_id"]),
            TableMode::Replace => panic!("account_usage_records 必须按主键合并"),
        }
        // 号池三表必须整体换
        assert!(matches!(table_mode("accounts"), TableMode::Replace));
        assert!(matches!(table_mode("account_limiter_events"), TableMode::Replace));
        assert!(matches!(table_mode("checkin_records"), TableMode::Replace));
    }

    /// `read_index` 的 hash 必须与它返回的字节**同源**：manifest 说 hash 是 X，
    /// 包里装的就必须是算出 X 的那份字节。
    ///
    /// 早先是「`tree_index()` 读一遍算 hash，再 `std::fs::read` 读一遍填内容」，
    /// 两次读之间文件被改就会出现不一致。接收端按 manifest 判「内容一致」，
    /// 于是新内容永远不落地 —— 而且没有任何报错。
    #[test]
    fn read_index_hash_matches_its_own_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "agent2api-sync-test-{}-{}",
            std::process::id(),
            logging::now_ms()
        ));
        let nested = dir.join("a");
        std::fs::create_dir_all(&nested).expect("建临时目录");
        // 同一目录下同名不同扩展名：临时文件命名冲突的历史坑，顺带钉一下
        std::fs::write(dir.join("SKILL.md"), b"md").expect("写 md");
        std::fs::write(dir.join("SKILL.json"), b"json").expect("写 json");
        std::fs::write(nested.join("x.txt"), b"nested").expect("写嵌套");

        let (index, contents) = read_index(&dir).expect("读索引");
        assert_eq!(index.len(), 3, "三个文件都要进索引");
        assert_eq!(contents.len(), 3, "三个文件都要有内容");
        for (path, (hash, size)) in &index {
            let bytes = contents.get(path).expect("索引里的路径必须在内容里");
            assert_eq!(*size as usize, bytes.len(), "{path} 的 size 对不上");
            assert_eq!(*hash, short_hash(bytes), "{path} 的 hash 与字节不同源");
        }
        // 路径一律用正斜杠（跨设备合并时 Windows / Linux 要能对上同一个键）
        assert!(index.keys().any(|path| path == "a/x.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
