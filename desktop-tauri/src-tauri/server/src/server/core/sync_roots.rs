//! 各模块的 WebDAV 远端根目录（技能仓库 / 用量统计 / 号池管家 / 记忆中枢）。
//!
//! ── 这层是干什么的 ──────────────────────────────────────────
//! 用户在「WebDAV 同步」页能分别指定四个模块传到网盘的哪个目录：
//!
//! ```text
//! 技能仓库   /agent2api/agent2api-skills
//! 用量统计   /agent2api/agent2api-usage
//! 号池管家   /agent2api/agent2api-pool
//! 记忆中枢   /agent2api/agent2api-memory
//! ```
//!
//! 这些是**远端目录名**，不是本机路径 —— 本机路径由各模块自己决定
//! （技能是 `skills_dir()`，记忆是 `store::root()`，用量 / 号池在 SQLite）。
//!
//! ── 目录名里的 `/` 表示层级（2026-12-10）────────────────────
//! 一个配置值可以是多层：`agent2api/agent2api-pool` 表示先 `agent2api` 再
//! `agent2api-pool` 两层目录。**四个模块统统收在一个父目录下**，网盘根上看
//! 到的就是一个 `agent2api/`，而不是四个平铺的 `agent2api-*`。
//!
//! 这件事必须在**所有**拼 URL 的地方口径一致。之前 `sync_modules` 用
//! `path_segments_mut().push()` 把整串压成一段（`/` → `%2F`），而
//! `memory/sync.rs` 用 `format!` 字符串拼接（真两层）—— 同一个配置值被解释
//! 成两个不同位置，两台机器各自都「同步成功」，数据却在两条平行线上。切段
//! 逻辑因此收在本模块，只此一份，谁拼 URL 都来取。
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

/// 四个模块共享的父目录。
///
/// 网盘根是用户和别人的文件混在一起的地方（坚果云的个人盘），四个 `agent2api-*`
/// 平铺在根上既乱又容易和别人的目录撞名。收进一个父目录之后，用户想「整个
/// agent2api 的数据移走 / 备份 / 删掉」只需要对一个目录操作。
///
/// 它只出现在 `default_root` 里，**不是**独立的配置项 —— 用户可以把某一格改成
/// 任意别的路径（含别的前缀、含更多层），这里只是默认值的前缀。
///
/// `allow(dead_code)`：生产代码里四个默认值是字面量（const 结构体字段不能
/// `concat!` 拼接），这个常量只被 `default_roots_share_prefix` 那条测试读。
/// 它存在的意义就是把「四个模块都在同一个父目录下」变成一条可断言的口径 ——
/// 谁改默认值改丢了前缀，测试立刻红。写成文档注释里的散文就没人守了。
#[cfg_attr(not(test), allow(dead_code))]
const ROOT_PREFIX: &str = "agent2api";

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
///
/// `default_root` 全部是 `<ROOT_PREFIX>/<模块名>` 两层 —— 见 `ROOT_PREFIX` 的
/// 说明，以及 `default_roots_share_prefix` 那条测试。
pub const MODULES: &[ModuleDef] = &[
    ModuleDef {
        id: "usage",
        label: "用量统计",
        default_root: "agent2api/agent2api-usage",
        // SQLite 表 → 走快照切片
        kind: ModuleKind::Tables(&["account_usage_records", "request_daily"]),
    },
    ModuleDef {
        id: "skills",
        label: "技能仓库",
        default_root: "agent2api/agent2api-skills",
        // 目录树 → 走记忆那套文件级三方合并
        kind: ModuleKind::Tree,
    },
    ModuleDef {
        id: "pool",
        label: "号池管家",
        default_root: "agent2api/agent2api-pool",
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
        default_root: "agent2api/agent2api-memory",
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

/// 这个值是不是**旧版的默认值**（单层平铺，如 `agent2api-pool`）。
///
/// ── 为什么要单独认它 ────────────────────────────────────────
/// 2026-12-10 把四个模块收进 `agent2api/` 父目录。默认值一改，**显式存过旧默认值
/// 的机器**会怎样？`roots()` 里 `from_config` 只看「这一格非空」，不看「它是不是
/// 旧默认值」—— 于是老机器继续用 `agent2api-pool`、新装的机器用
/// `agent2api/agent2api-pool`，正是这次事故的分叉形态，只不过方向反过来。
///
/// 所以把「旧默认值」判成「没配过」，让它跟着新默认值走。判据是「值与新默认
/// 值的最后一段相同」——旧默认值就是新默认值剥掉父目录，这条等价关系比硬编码
/// 一张对照表更难写错（改默认值时会自动跟着变）。
///
/// ⚠️ 这会把「用户自己起名叫 `agent2api-pool`」也一起迁走。现实里没有人会把
/// 默认值原样手抄一遍当成自定义名 —— 而如果他真这么做了，迁移后的位置也更符合
/// 他想要的语义（还是那个模块、还是那批数据）。真正自定义过的（`my-backup`、
/// `work/pool`）不受影响，因为最后一段对不上。
fn is_legacy_default(id: &str, value: &str) -> bool {
    let Some(module) = find(id) else {
        return false;
    };
    if value.contains('/') {
        return false;
    }
    module
        .default_root
        .rsplit('/')
        .next()
        .is_some_and(|tail| tail == value)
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
            // 显式配过、而且不是旧版默认值 —— 这才是「用户真的要这个路径」。
            // 存过旧默认值的（`agent2api-pool`）算「没配过」，跟着新默认走，
            // 见 `is_legacy_default` 里那段「为什么要单独认它」。
            let migrated = is_legacy_default(module.id, &custom);
            let from_config = !custom.is_empty() && !migrated;
            // 先记下「这一格是不是用户自己配过」，再把 `custom` move 进 `root`。
            // 反过来写（先 move 后借用）编译不过 —— 第一版就是这么错的。
            //
            // 三个分支的顺序不能换：
            //   ① 用户真配过 → 用他的值（最高优先级，`sync.remoteDir` 不许盖）；
            //   ② 存过旧版单层默认值 → 直接用新默认。**不能落到 ③** ——
            //      `syncModuleRoots.memory` 写了 `agent2api-memory`、而
            //      `sync.remoteDir` 是别的自定义值时，落到 ③ 会让老配置项
            //      反过来盖掉用户在新位置上的意图；
            //   ③ 没配过 → 老配置项回落，或出厂默认。
            let root = if from_config {
                custom
            } else if migrated {
                module.default_root.to_string()
            } else {
                let legacy = legacy_root(module.id);
                // 老配置项 `sync.remoteDir` 同理：它存的也可能是旧默认值
                // （`agent2api-memory`），那就一并不算数。
                if legacy.is_empty() || is_legacy_default(module.id, &legacy) {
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
                // 前端要显示「这一格是不是被改过」，好给一个「恢复默认」的落点。
                // 迁移过来的不算「改过」—— 它现在就是默认值。
                "custom": root != module.default_root,
                // 值来自老配置项而不是 `syncModuleRoots` —— 前端可以据此提示
                // 「这一格沿用了旧配置，保存一次就会写进新位置」
                "legacy": !from_config && root != module.default_root,
                // 存过旧版单层默认值、这轮按新默认（两层）解析。
                // 界面据此提示一句「目录位置变了」，否则用户会发现网盘上
                // 突然多出一个 agent2api/ 而他没动过任何设置。
                "migrated": migrated,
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

/// 目录名 → URL 路径段。**全仓唯一的切段口径，谁拼 URL 都来这里取。**
///
/// `agent2api/agent2api-pool` → `["agent2api", "agent2api-pool"]`
///
/// ── 为什么必须切，不能整串当一段 ────────────────────────────
/// `url` crate 的 `path_segments_mut().push()` 会把 `/` **编码成 `%2F`**（官方
/// 文档：「except that `%` and `/` characters are also encoded」，示例
/// `.push("2/100%.png")` → `2%2F100%25.png`）。整串 push 进去，网盘上只会建出
/// **一个名字里带斜杠的目录**，不是两层。
///
/// 2026-12-10 就是这么分叉的：`sync_modules` 走 `push`（`%2F` 单段）、
/// `memory/sync.rs` 走 `format!` 字符串拼接（真两层）。同一个配置值指向两个
/// 位置，两台机器界面都显示「同步成功」，数据却在两条平行线上，最后一台把
/// 另一台的 13 个账号清空了。
///
/// 空段（`a//b`、首尾斜杠）在这里被滤掉而不是报错：`save` 已经挡住了 `//`
/// 和首尾斜杠，能走到这里的都是清洗过的值；万一有老配置带着，滤掉比让整次
/// 同步失败合理 —— 但要保证 `a//b` 与 `a/b` 不会指向不同位置。
pub fn segments_of(root: &str) -> Vec<String> {
    root.split('/')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

/// 目录名是否合法（拼进 URL 前必须过这一关）。
///
/// 几个字符能直接改变 URL 语义，逐条挡：
/// - `..` 能跳出同步根，写到别人的目录里去；
/// - `?` / `#` 会被当成 query / fragment，后面的段全被吃掉；
/// - `//`（含首尾）会产生空段，`a//b` 与 `a/b` 在不同服务端上可能落到两个位置。
///
/// **单个 `/` 是合法的** —— 它表示层级（见 `segments_of`）。
fn check_root(text: &str) -> Result<(), String> {
    if text.contains("..") {
        return Err(format!("目录名不能包含 `..`：{text}"));
    }
    if text.contains('?') || text.contains('#') {
        return Err(format!("目录名不能包含 `?` 或 `#`：{text}"));
    }
    if text.contains("//") {
        return Err(format!("目录名不能包含连续斜杠：{text}"));
    }
    if text.starts_with('/') || text.ends_with('/') {
        return Err(format!("目录名不能以斜杠开头或结尾：{text}"));
    }
    if text.split('/').any(|part| part.trim().is_empty()) {
        // `a/ /b` 这种：段里全是空格，切完会被 `segments_of` 滤掉，
        // 等于用户以为写了两层实际只有一层 —— 报错比静默吞掉好。
        return Err(format!("目录名里每一层都不能为空：{text}"));
    }
    Ok(())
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
        // 目录名会拼进 URL，几个字符能直接改变语义 —— 判据在 `check_root`。
        // 注意：**单个 `/` 现在是合法的**（它表示层级，默认值就是两层）。
        if let Err(reason) = check_root(&text) {
            return Err(format!("{}的{reason}", module.label));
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
            assert!(error.contains("不能"), "「{bad}」应被拒，实际：{error}");
        }
    }

    /// 单个 `/` 必须被**接受** —— 它是层级分隔符，默认值就是两层。
    ///
    /// 2026-12-10 之前这里一律拒绝，用户只能写平铺的单层目录；而记忆模块那条
    /// 链路又用 `format!` 把 `/` 当真的层级用，于是「同一个配置值指向两个位置」。
    /// 这条测试锁住「多层可用」这个前提，别让校验又缩回去。
    #[test]
    fn save_accepts_nested_path() {
        // 校验通过即返回 Ok；写库在没有 DB 时静默跳过，不影响判据。
        assert!(check_root("agent2api/agent2api-pool").is_ok());
        assert!(check_root("a/b/c/d").is_ok());
    }

    /// 首尾斜杠与空层要拒：`a/ /b` 切完只剩两层，用户以为写了三层。
    #[test]
    fn check_root_rejects_empty_segment() {
        for bad in ["a/ /b", "a/\t/b"] {
            assert!(check_root(bad).is_err(), "「{bad}」应被拒");
        }
        // `save` 会先 `trim_matches('/')`，所以首尾斜杠本身到不了这里；
        // 直接调 `check_root` 也要挡住 —— 万一以后有人绕过 `save` 拼路径。
        assert!(check_root("/a").is_err());
        assert!(check_root("a/").is_err());
    }

    /// 切段口径：`/` 是层级，不是普通字符。
    ///
    /// 这条与 `sync_modules` / `memory::sync` 的 URL 拼装直接相关：`url` crate 的
    /// `push()` 会把 `/` 编码成 `%2F`（单段），所以必须先切段再 push。
    #[test]
    fn segments_of_splits_on_slash() {
        assert_eq!(
            segments_of("agent2api/agent2api-pool"),
            vec!["agent2api".to_string(), "agent2api-pool".to_string()]
        );
        assert_eq!(segments_of("single"), vec!["single".to_string()]);
        // 清洗：空段滤掉（`save` 已挡住，这里是第二道）
        assert_eq!(
            segments_of("/a//b/"),
            vec!["a".to_string(), "b".to_string()]
        );
        assert!(segments_of("").is_empty());
    }

    /// 旧版单层默认值必须被判成「没配过」，跟着新默认（两层）走。
    ///
    /// 不这么做的话：老机器继续用 `agent2api-pool`、新机器用
    /// `agent2api/agent2api-pool`，正是这次事故的分叉形态反向重演。
    #[test]
    fn legacy_single_layer_default_is_migrated() {
        for module in MODULES {
            // 旧默认值 = 新默认值剥掉父目录
            let old = module
                .default_root
                .rsplit('/')
                .next()
                .expect("默认值非空");
            assert!(
                is_legacy_default(module.id, old),
                "{} 的旧默认值「{old}」应被判为待迁移",
                module.id
            );
            // 新默认值自己不该被当成旧值
            assert!(!is_legacy_default(module.id, module.default_root));
            // 真正的自定义名不能被迁走
            assert!(!is_legacy_default(module.id, "my-backup"));
            assert!(!is_legacy_default(module.id, "work/pool"));
        }
    }

    /// 旧配置项 `sync.remoteDir` 里存的若也是旧默认值，同样不算数。
    ///
    /// 否则升级后记忆会卡在单层 `agent2api-memory`，而另外三个模块已经在
    /// `agent2api/` 下面 —— 四个模块分处两个父目录。
    #[test]
    fn legacy_config_item_default_is_ignored() {
        assert!(is_legacy_default("memory", "agent2api-memory"));
        assert!(!is_legacy_default("memory", "my-memory"));
    }

    /// 分支顺序回归：`migrated` 必须优先于 `sync.remoteDir` 回落。
    ///
    /// 这台机器上可能同时存在两个配置：
    ///   · `syncModuleRoots.memory = "agent2api-memory"`（旧默认值，显式存过）
    ///   · `sync.remoteDir = "my-old-memory"`（更老的配置项，当年自定义过）
    ///
    /// 正确的结论是「用新默认 `agent2api/agent2api-memory`」—— 新配置项就算写的
    /// 是旧默认值，也表达过「我要走默认布局」的意思；让更老的配置项盖掉它，等于
    /// 用户在新版页面上改过却没生效。
    ///
    /// 这里把 `roots()` 里那段分支逻辑单独抄出来验顺序 —— `roots()` 要读磁盘上的
    /// 配置，测不到「顺序」这件事本身，而顺序错了正是最难发现的那类 bug。
    #[test]
    fn migrated_beats_legacy_config_fallback() {
        let module = find("memory").expect("memory 模块必须存在");
        // 把 `roots()` 的分支判据原样复刻一遍（改逻辑必须同步改这里）
        let resolve = |custom: &str, legacy: &str| -> String {
            let custom = custom.trim().trim_matches('/').to_string();
            let migrated = is_legacy_default(module.id, &custom);
            let from_config = !custom.is_empty() && !migrated;
            if from_config {
                custom
            } else if migrated {
                module.default_root.to_string()
            } else if legacy.is_empty() || is_legacy_default(module.id, legacy) {
                module.default_root.to_string()
            } else {
                legacy.to_string()
            }
        };

        // ① 新配置项 = 旧默认值，老配置项 = 自定义 → 仍然走新默认（本条回归的核心）
        assert_eq!(
            resolve("agent2api-memory", "my-old-memory"),
            "agent2api/agent2api-memory",
            "migrated 必须优先于 sync.remoteDir 回落"
        );
        // ② 新配置项 = 真自定义 → 用它，老配置项不许盖
        assert_eq!(resolve("work/mem", "my-old-memory"), "work/mem");
        // ③ 两边都没配 → 新默认
        assert_eq!(resolve("", ""), "agent2api/agent2api-memory");
        // ④ 只有老配置项有值（非旧默认）→ 沿用老配置（升级不丢数据）
        assert_eq!(resolve("", "my-old-memory"), "my-old-memory");
        // ⑤ 老配置项存的也是旧默认值 → 不算数，用新默认
        assert_eq!(resolve("", "agent2api-memory"), "agent2api/agent2api-memory");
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

    /// 四个模块的默认目录必须在**同一个父目录**下。
    ///
    /// 用户明确要求「四个模块都放 agent2api/」—— 网盘根上应该只看到一个
    /// `agent2api/`，而不是四个平铺的 `agent2api-*`。这条测试锁住那个父目录
    /// 就是 `ROOT_PREFIX`，谁改默认值改丢了前缀都会红。
    #[test]
    fn default_roots_share_prefix() {
        for module in MODULES {
            let segments = segments_of(module.default_root);
            assert!(
                segments.len() >= 2,
                "{} 的默认目录必须是多层（父目录/模块名），实际：{}",
                module.id,
                module.default_root
            );
            assert_eq!(
                segments[0], ROOT_PREFIX,
                "{} 的默认目录不在 {ROOT_PREFIX}/ 下：{}",
                module.id, module.default_root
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
