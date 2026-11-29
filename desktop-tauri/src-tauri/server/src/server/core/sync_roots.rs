//! 各模块的 WebDAV 远端根目录（技能仓库 / 用量统计 / 号池管家 / 记忆中枢）。
//!
//! ── 这层是干什么的 ──────────────────────────────────────────
//! 用户在「WebDAV 同步」页能分别指定四个模块传到网盘的哪个目录：
//!
//! ```text
//! 技能仓库   /agent2api-skills
//! 用量统计   /agent2api-usage
//! 号池管家   /agent2api-pool
//! 记忆中枢   /agent2api-memory
//! ```
//!
//! 这些是**远端目录名**，不是本机路径 —— 本机路径由各模块自己决定
//! （技能是 `skills_dir()`，记忆是 `store::root()`，用量 / 号池在 SQLite）。
//!
//! ── 为什么要分模块目录 ──────────────────────────────────────
//! 四个模块的数据形态完全不同（目录树 / SQLite 表 / kv 键），变更频率也差很多
//! （号池几乎每天动，技能仓库一个月不动一次）。混在一个目录里传，任何一次同步
//! 都要把四份数据一起打包上传 —— 既慢，又让「只想同步技能」变成不可能。
//!
//! ── 与记忆同步引擎的关系 ────────────────────────────────────
//! 记忆中枢仍然走 `memory/sync.rs` 那套「整包 + 三方合并」引擎（它的数据是
//! 长期事实，必须逐文件仲裁），本模块只负责回答「它的远端目录叫什么」。
//! 技能仓库走同一套引擎的文件级合并（同样是目录树）；用量统计与号池管家是
//! SQLite 数据，走 `cloud_sync` 的快照机制按表切片。
//!
//! ── 配置键 ──────────────────────────────────────────────────
//! 存在 kv 保留键 `syncModuleRoots` 里（JSON 对象）。四个键各有一个默认值，
//! 用户清空某一格时退回默认 —— 空目录名会拼出 `https://host//` 这种 URL，
//! 多数服务端能容忍，但错误信息里那串双斜杠看起来像客户端 bug。

use serde_json::{json, Value};

use crate::server::access;

/// 配置键（kv 保留键，见 `db::schema::RESERVED_KV_KEYS`）
pub const KV_KEY: &str = "syncModuleRoots";

/// 四个模块的稳定 id。顺序即界面上从上到下的顺序。
///
/// ── 顺序为什么是「用量 → 技能 → 号池 → 记忆」（2026-11-29）──────
/// 照着 AgentHub 的「快捷同步」卡排的（`用量同步` / `技能同步` /
/// `号池管家 · 号池同步` / `记忆中枢同步`）。这不是随手排的：它是**数据量从小到大、
/// 失败概率从高到低**的顺序。用量统计几十行、秒级完成，用户点一下就知道通道通不通；
/// 技能仓库几百个文件、要打整包；号池带凭据，配错账号会整包解不开；记忆最后，
/// 因为它最重也最不该被顺手点。照这个顺序往下点，前面的成功会给人继续的底气。
///
/// 为什么用 `&'static str` 而不是 enum：这些 id 会出现在配置 JSON、日志和
/// 前端的 `data-*` 上，字符串比序列化过的 enum 更好排查；而它们只在编译期
/// 出现，拼错的代价由 `MODULES` 表本身兜住（没有第 5 个模块）。
pub const MODULES: &[ModuleDef] = &[
    ModuleDef {
        id: "usage",
        label: "用量统计",
        default_root: "agent2api-usage",
        // SQLite 表 → 走快照切片
        kind: ModuleKind::Tables(&["account_usage_records", "request_daily"]),
    },
    ModuleDef {
        id: "skills",
        label: "技能仓库",
        default_root: "agent2api-skills",
        // 目录树 → 走记忆那套文件级三方合并
        kind: ModuleKind::Tree,
    },
    ModuleDef {
        id: "pool",
        label: "号池管家",
        default_root: "agent2api-pool",
        // 「连账号状态一起」—— 号池不是一个账号列表，而是三张表凑出的一个状态机：
        //   · `accounts`               账号本体（启用/停用、优先级、凭据）
        //   · `account_limiter_events` 限流事件（决定某个账号此刻还能不能用）
        //   · `checkin_records`        签到结果（决定账号还能活跃多久）
        // 只传 `accounts` 会在另一台机器上出现「账号都在，但全被判成限流中」——
        // 那个状态没有任何本机事件支撑，看起来像号池坏了。
        kind: ModuleKind::Tables(&[
            "accounts",
            "account_limiter_events",
            "checkin_records",
        ]),
    },
    ModuleDef {
        id: "memory",
        label: "记忆中枢",
        default_root: "agent2api-memory",
        // 记忆由 `memory/sync.rs` 自己传，这里只提供目录名
        kind: ModuleKind::Memory,
    },
];

/// 模块的数据形态 —— 决定它由哪个同步通道承载。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleKind {
    /// 目录树（技能仓库）：文件级三方合并
    Tree,
    /// SQLite 表（用量 / 号池）：快照切片
    Tables(&'static [&'static str]),
    /// 记忆：由 `memory/sync.rs` 独立处理，这里只给目录名
    Memory,
}

/// 一个模块的定义。
pub struct ModuleDef {
    pub id: &'static str,
    pub label: &'static str,
    pub default_root: &'static str,
    pub kind: ModuleKind,
}

impl ModuleDef {
    /// 这个模块是否由本模块（`sync_roots`）承载同步。
    ///
    /// 记忆中枢返回 false：它有自己的引擎和页面入口，本模块只借用它的目录名，
    /// 避免出现「两处都能触发记忆同步」这种会互相打架的入口。
    pub fn self_managed(&self) -> bool {
        !matches!(self.kind, ModuleKind::Memory)
    }
}

/// 按 id 找模块定义。
pub fn find(id: &str) -> Option<&'static ModuleDef> {
    MODULES.iter().find(|item| item.id == id)
}

/// 老配置的回落来源：记忆模块在 2026-11-25 之前只有一个 `sync.remoteDir`
/// 配置项，用户可能早就把它改成了自己的目录名。这一格现在被并进
/// `syncModuleRoots.memory`，但老配置里没有后者 —— 不回落到它，用户升级后
/// 记忆就会突然传到一个新目录，两台设备各传一份、谁也看不到谁的数据。
///
/// 只对 `memory` 生效：其余三个模块从来没有过独立配置项，不存在历史值。
fn legacy_root(id: &str) -> String {
    if id != "memory" {
        return String::new();
    }
    crate::server::core::memory::config::text_of("sync.remoteDir")
        .trim()
        .trim_matches('/')
        .to_string()
}

/// 读用户配置的四个目录名（缺项补默认、空串补默认）。
///
/// 每次调用都重读配置：这一层只被页面渲染和同步入口调用，不是热路径；
/// 而目录名改错会让两台设备各写一个互不相干的包（两边都报成功却看不到对方的
/// 数据），所以宁可每次读，也不做一层会过期的缓存。
pub fn roots() -> Vec<Value> {
    let stored = access::kv_get(KV_KEY).unwrap_or_default();
    let parsed: Value = serde_json::from_str(&stored).unwrap_or_else(|_| json!({}));
    MODULES
        .iter()
        .map(|module| {
            let custom = parsed
                .get(module.id)
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .trim_matches('/')
                .to_string();
            // 先记下「这一格是不是用户自己配过」，再把 `custom` move 进 `root`。
            // 反过来写（先 move 后借用）编译不过 —— 第一版就是这么错的。
            let from_config = !custom.is_empty();
            let root = if from_config {
                custom
            } else {
                let legacy = legacy_root(module.id);
                if legacy.is_empty() {
                    module.default_root.to_string()
                } else {
                    legacy
                }
            };
            json!({
                "id": module.id,
                "label": module.label,
                "root": root,
                "defaultRoot": module.default_root,
                // 前端要显示「这一格是不是被改过」，好给一个「恢复默认」的落点
                "custom": root != module.default_root,
                // 值来自老配置项而不是 `syncModuleRoots` —— 前端可以据此提示
                // 「这一格沿用了旧配置，保存一次就会写进新位置」
                "legacy": !from_config && root != module.default_root,
            })
        })
        .collect()
}

/// 单个模块的生效远端目录名（不带前后斜杠）。
pub fn root_of(id: &str) -> String {
    roots()
        .into_iter()
        .find(|row| row.get("id").and_then(Value::as_str) == Some(id))
        .and_then(|row| row.get("root").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| find(id).map(|m| m.default_root.to_string()).unwrap_or_default())
}

/// 保存四个目录名（部分更新：只写传进来的键）。
///
/// 返回值是保存后的整份生效值，前端直接拿它铺输入框 —— 不用再发一次 GET，
/// 也就不会出现「保存成功但框里还是旧值」这种中间态。
pub fn save(patch: &Value) -> Result<Vec<Value>, String> {
    let Some(input) = patch.as_object() else {
        return Err("目录配置必须是 JSON 对象".to_string());
    };
    let stored = access::kv_get(KV_KEY).unwrap_or_default();
    let mut next: serde_json::Map<String, Value> =
        serde_json::from_str::<Value>(&stored).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();

    for (id, value) in input {
        let Some(module) = find(id) else {
            return Err(format!("未知模块：{id}"));
        };
        let text = value.as_str().unwrap_or("").trim().trim_matches('/').to_string();
        // 目录名会拼进 URL，几个字符能直接改变语义，这里逐条挡住：
        // `..` 能跳出同步根、`?`/`#` 会被当成 query/fragment、`//` 会产生空段。
        if text.contains("..") || text.contains('?') || text.contains('#') || text.contains("//") {
            return Err(format!(
                "{}的目录名不能包含 `..`、`?`、`#` 或连续斜杠：{text}",
                module.label
            ));
        }
        if text.is_empty() {
            // 空 = 恢复默认（而不是「写到网盘根目录」—— 那会和别人的数据混在一起）
            next.remove(id);
        } else {
            next.insert(id.clone(), json!(text));
        }
    }

    let text = serde_json::to_string(&next).map_err(|error| format!("序列化失败：{error}"))?;
    access::kv_put(KV_KEY, &text);
    Ok(roots())
}

/// 清掉某个模块的自定义目录（恢复默认）。
pub fn reset(id: &str) -> Result<Vec<Value>, String> {
    if find(id).is_none() {
        return Err(format!("未知模块：{id}"));
    }
    save(&json!({ id: "" }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 目录名的校验规则必须挡在 `save` 里，而不是等到拼 URL 时才炸。
    ///
    /// 四种字符各自能改变 URL 语义：`..` 跳出同步根、`?` 变查询串、`#` 变片段、
    /// `//` 产生空段（`https://host//x` 多数服务端容忍，但日志里那串双斜杠会被
    /// 当成客户端 bug 报上来）。这条测试锁的是「一个都没漏」。
    ///
    /// 校验在写库**之前**执行，所以没有 DB 时（单测环境）也会先返回错误，
    /// 不会因为 `kv_put` 静默跳过而误判成「保存成功」。
    #[test]
    fn save_rejects_url_metacharacters() {
        for bad in ["../escape", "a?x=1", "a#frag", "a//b"] {
            let error = save(&json!({ "skills": bad })).expect_err(bad);
            assert!(error.contains("不能包含"), "「{bad}」应被拒，实际：{error}");
        }
    }

    /// 未知模块必须在写入前就报错 —— 否则 `next` 里会留下一个永远不会被读到的键。
    #[test]
    fn save_rejects_unknown_module() {
        assert!(save(&json!({ "prompts": "whatever" })).is_err());
    }

    /// 默认目录名必须互不相同：四个模块指向同一个远端目录会让两套数据互相覆盖
    /// （表类模块的 `snapshot.json` 直接同名，技能仓库的包名则是 `<device>.tar.gz`）。
    #[test]
    fn default_roots_are_distinct() {
        let mut seen = std::collections::BTreeSet::new();
        for module in MODULES {
            assert!(
                seen.insert(module.default_root),
                "默认目录名重复：{}",
                module.default_root
            );
        }
    }

    /// 记忆是唯一 `self_managed() == false` 的模块：它的「立即同步」走
    /// `/api/memory/sync/run`（带冲突队列），本模块的 `/run` 不该接它。
    #[test]
    fn only_memory_is_not_self_managed() {
        for module in MODULES {
            assert_eq!(
                module.self_managed(),
                module.id != "memory",
                "{} 的 selfManaged 判据不对",
                module.id
            );
        }
    }

    /// 号池必须连账号状态一起传。
    ///
    /// 只传 `accounts` 时，另一台机器上的「这个账号现在还能不能用」没有任何
    /// 事件支撑 —— 界面会把整池判成限流中。这条测试锁住三张表都在范围里。
    #[test]
    fn pool_carries_account_state() {
        let pool = find("pool").expect("pool 模块必须存在");
        let ModuleKind::Tables(tables) = pool.kind else {
            panic!("pool 应该是表类模块");
        };
        for table in ["accounts", "account_limiter_events", "checkin_records"] {
            assert!(tables.contains(&table), "号池少了 {table}");
        }
    }
}
