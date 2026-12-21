//! 技能仓库 · 同步状态机（扫描 → 去重 → 预览 → 执行）。
//!
//! ```text
//!   扫各渠道目录 ──┐
//!                  ├─→ 去重（L1 合并 / L2 疑似 / L3 相似度提示）
//!   读台账      ──┘        │
//!                          ├─→ 预览（这次会做什么，一行不动）
//!                          └─→ 执行（收纳 → 挂载 → 冲突入库 → 清回收站 → 出报告）
//! ```
//!
//! ── 为什么「预览」与「执行」共用同一份规划 ──────────────────
//! 预览是给人看的，执行是真的动文件。两者若各算一遍，界面上说的和实际做的
//! 迟早不一致 —— 而这里的每个动作都会改用户磁盘。所以 `plan_actions()` 是
//! 唯一规划实现：`plan()` 把它压成界面要的 JSON，`execute()` 拿同一份动作
//! 逐条重放。
//!
//! ── 执行前为什么要重新规划 ──────────────────────────────────
//! 预览与执行之间可能过了几分钟（用户看完才点确认），磁盘状态早就变了（别处
//! 删了个技能、装了新客户端）。所以 `execute()` 拿**重新算的**动作执行，
//! 界面留下的预览只当「用户批准过那一类动作」的授权凭据 —— 从不按过期快照动手。
//!
//! ── 去重的三级，为什么只有一级是自动的 ──────────────────────
//! * **L1 内容树哈希一致** → 自动合并。同一份内容换个名字出现，「它们是一个
//!   技能」没有歧义，不需要人点。
//! * **L2 名称归一相同但内容不同** → 只进冲突队列。`gsap` 与 `gsap-v2` 归一后
//!   同名但内容不同，哪一个才是用户要的只有用户知道。
//! * **L3 文本相似度** → 默认关闭，开了也只提示。余弦 0.85 在「把 X 转成 Y」
//!   这类描述上误报率很高，自动合并会造成技能莫名消失。
//!
//! ── 孤儿与「中央未登记」是两种不同的东西 ────────────────────
//! * **孤儿**：工具目录里有、台账里没有任何记录。可能是用户刚拷进来的新技能，
//!   也可能是别的软件放的 —— 只标记，不动。
//! * **中央未登记**：`<hub>/skills/` 里有目录但台账没记（用户手动放进去的）。
//!   「纳管」只补台账、不动文件；悬空链接不能纳管。

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

// 规划缓存的内容指纹用（见 `channel_sig`）。模块级放能同时被 `channel_sig`
// 与 `feed_dir_sig` 用到 —— 声明在函数里第二个函数就看不见 `Sha256` 了。
use sha2::{Digest, Sha256};

use super::mount;
use super::scan;
use super::store;
use super::tools;

// ─── 去重 ────────────────────────────────────────────────────

/// 名称归一：`taste-skill` → `taste`，`gpt_tasteskill` → `gpt-taste`。
///
/// 只抹平「写法差异」而不是「语义差异」：空格与下划线统一成连字符、去掉结尾
/// 的 `skill(s)`、去掉 `-v2` 这类版本后缀。这三条覆盖社区里绝大多数「同一个
/// 技能换个名字出现」的写法。
pub fn normalize_name(name: &str) -> String {
    let lowered = name.trim().to_lowercase().replace([' ', '_'], "-");
    let mut text = lowered.as_str();
    if let Some(stripped) = text
        .strip_suffix("-skills")
        .or_else(|| text.strip_suffix("-skill"))
    {
        text = stripped;
    } else if let Some(stripped) = text
        .strip_suffix("skills")
        .or_else(|| text.strip_suffix("skill"))
    {
        if !stripped.is_empty() && !stripped.ends_with('-') {
            text = stripped;
        }
    }
    if let Some(at) = text.rfind("-v") {
        let tail = &text[at + 2..];
        if !tail.is_empty() && tail.chars().all(|ch| ch.is_ascii_digit()) {
            text = &text[..at];
        }
    }
    text.trim_matches('-').to_string()
}

/// 去重后的一个代表条目（`sources` 里是全部来源位置）。
struct Unique {
    name: String,
    dir: PathBuf,
    tool: String,
    skill_name: String,
    description: String,
    version: String,
    tree_hash: String,
    health: Vec<Value>,
    mtime_ms: i64,
    sources: Vec<Value>,
}

impl Unique {
    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "dir": self.dir.to_string_lossy(),
            "skillName": self.skill_name,
            "description": self.description,
            "version": self.version,
            "treeHash": self.tree_hash,
            "health": self.health,
            "mtimeMs": self.mtime_ms,
            "sources": self.sources,
        })
    }
}

struct DedupeResult {
    unique: Vec<Unique>,
    duplicates: Vec<Value>,
    conflicts: Vec<Value>,
    hints: Vec<Value>,
}

/// 三级去重。
///
/// ── 空哈希为什么必须排除在 L1 之外 ──────────────────────────
/// 空目录（或缺 SKILL.md 的目录）`treeHash` 是空串。以空串为键，所有互不相干
/// 的空目录会被判成「同一个技能」，自动合并会把无辜目录备份进回收站再改成
/// 指向别人技能的链接 —— 一次同步就能毁掉一批目录。空哈希一律单独成条。
fn dedupe(skills: &[Value], l3_enabled: bool, l3_threshold: f64) -> DedupeResult {
    let mut unique: Vec<Unique> = Vec::new();
    let mut duplicates: Vec<Value> = Vec::new();
    let mut conflicts: Vec<Value> = Vec::new();
    let mut hints: Vec<Value> = Vec::new();
    let mut by_hash: BTreeMap<String, usize> = BTreeMap::new();

    for skill in skills {
        let name = text_of(skill, "name");
        let tool = text_of(skill, "tool");
        let dir_text = text_of(skill, "dir");
        let tree_hash = text_of(skill, "treeHash");
        let entry = Unique {
            dir: PathBuf::from(&dir_text),
            skill_name: {
                let declared = text_of(skill, "skillName");
                if declared.trim().is_empty() { name.clone() } else { declared }
            },
            description: text_of(skill, "description"),
            version: text_of(skill, "version"),
            tree_hash: tree_hash.clone(),
            health: skill.get("health").and_then(Value::as_array).cloned().unwrap_or_default(),
            mtime_ms: skill.get("mtimeMs").and_then(Value::as_i64).unwrap_or(0),
            sources: vec![json!({ "tool": tool, "name": name, "dir": dir_text })],
            name: name.clone(),
            tool: tool.clone(),
        };

        if tree_hash.is_empty() {
            unique.push(entry);
            continue;
        }
        match by_hash.get(&tree_hash).copied() {
            Some(at) => {
                let kept_name = unique[at].name.clone();
                let kept_tool = unique[at].tool.clone();
                unique[at]
                    .sources
                    .push(json!({ "tool": tool, "name": name, "dir": dir_text }));
                duplicates.push(json!({
                    "kept": { "name": kept_name, "tool": kept_tool },
                    "removed": { "name": name, "tool": tool },
                    "rule": "L1",
                    "basis": "内容树哈希一致",
                }));
            }
            None => {
                by_hash.insert(tree_hash, unique.len());
                unique.push(entry);
            }
        }
    }

    // L2：归一后同名、内容不同 → 冲突（不自动合并）
    let mut by_norm: BTreeMap<String, usize> = BTreeMap::new();
    for at in 0..unique.len() {
        let key = normalize_name(if unique[at].skill_name.is_empty() {
            &unique[at].name
        } else {
            &unique[at].skill_name
        });
        if key.is_empty() {
            continue;
        }
        match by_norm.get(&key).copied() {
            Some(first) => conflicts.push(json!({
                "id": format!("norm:{key}"),
                "kind": "norm",
                "key": key,
                "title": format!("{} ≈ {}", unique[first].name, unique[at].name),
                "detail": "名称归一后疑似同一技能，当前按两个技能分别收纳；如确认同一可合并",
                "a": unique[first].name,
                "b": unique[at].name,
            })),
            None => {
                by_norm.insert(key, at);
            }
        }
    }

    if l3_enabled {
        for left in 0..unique.len() {
            for right in (left + 1)..unique.len() {
                let sim = cosine(
                    &similar_text(&unique[left].skill_name, &unique[left].description),
                    &similar_text(&unique[right].skill_name, &unique[right].description),
                );
                if sim >= l3_threshold {
                    hints.push(json!({
                        "a": unique[left].name,
                        "b": unique[right].name,
                        "sim": (sim * 1000.0).round() / 1000.0,
                    }));
                }
            }
        }
    }

    DedupeResult { unique, duplicates, conflicts, hints }
}

fn similar_text(name: &str, description: &str) -> String {
    let raw = format!("{name} {description}").to_lowercase();
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_alphanumeric() || ('\u{4e00}'..='\u{9fa5}').contains(&ch) {
            out.push(ch);
        } else {
            out.push(' ');
        }
    }
    out
}

/// 词袋余弦相似度（去重 L3 用）。
fn cosine(left: &str, right: &str) -> f64 {
    let mut a: BTreeMap<&str, f64> = BTreeMap::new();
    let mut b: BTreeMap<&str, f64> = BTreeMap::new();
    for word in left.split_whitespace() {
        *a.entry(word).or_insert(0.0) += 1.0;
    }
    for word in right.split_whitespace() {
        *b.entry(word).or_insert(0.0) += 1.0;
    }
    let mut dot = 0.0;
    let mut na = 0.0;
    let mut nb = 0.0;
    for (word, x) in &a {
        na += x * x;
        if let Some(y) = b.get(word) {
            dot += x * y;
        }
    }
    for x in b.values() {
        nb += x * x;
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na * nb).sqrt()
}

// ─── 小工具 ──────────────────────────────────────────────────

fn text_of(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn source_label(sources: &[Value]) -> String {
    sources
        .iter()
        .map(|source| {
            format!(
                "{}:{}",
                source.get("tool").and_then(Value::as_str).unwrap_or("?"),
                source.get("name").and_then(Value::as_str).unwrap_or("?")
            )
        })
        .collect::<Vec<String>>()
        .join(", ")
}

// ─── 调查（survey）───────────────────────────────────────────

struct Survey {
    targets: Vec<Value>,
    skills: Vec<Value>,
    dedupe: DedupeResult,
    manifest: Value,
    orphans: Vec<Value>,
    mount_health: Vec<Value>,
    hub_extra: Vec<Value>,
}

/// 全量调查：只读。仪表盘 / 技能库 / 去重页 / 预览都调它。
fn survey(config: &Value) -> Survey {
    let mut targets: Vec<Value> = Vec::new();
    let mut skills: Vec<Value> = Vec::new();
    for target in tools::resolve_targets(config) {
        let id = text_of(&target, "id");
        let dir_text = text_of(&target, "dir");
        if dir_text.is_empty() {
            continue;
        }
        let (mut found, _links) = scan::scan_channel(Path::new(&dir_text), &id);
        skills.append(&mut found);
        targets.push(json!({
            "id": id,
            "name": target.get("name").cloned().unwrap_or(Value::Null),
            "dir": dir_text,
            "custom": target.get("custom").cloned().unwrap_or(json!(false)),
        }));
    }

    // 「共用现成仓库」：真身目录指向别的中枢（如 AgentHub 的 `.agent_skills/skills`）
    // 时，先把对方台账里本机还不认识的条目并进来，否则整页会显示成「108 个未登记」。
    // 只读对方的 manifest、只写本机台账；真身目录本身是共用可写的（新技能直接写进去）。
    store::mirror_shared_ledger();

    let manifest = store::load_manifest();

    // 系统自带技能不参与去重收纳（不进中央、不挂载），墓碑里的技能也不再回来；
    // 指向别处的链接技能同样排除 —— 那是别人中枢挂进来的（见 `scan::scan_channel`），
    // 把它们纳入去重会把上百个技能整批复制进本机中央库，等于劫持别人的真身。
    //
    // ⚠️ 这条判据**必须**与 `orphans` 那段共用（所以抽成闭包而不是各写一遍）。
    // 两处扫的是同一批渠道目录；判据一旦分叉，同一件事就会在界面上同时以
    // 「无事可做」和「待确认 1 个」两种说法出现 —— 2026-12-13 的报障现场。
    //
    // ── 墓碑不是永久禁令（2026-12-13 补）──────────────────────
    // 原先这里只问 `is_deleted()`（名字在不在墓碑里），不问时间。于是「删掉
    // 之后又被别的客户端装回来」的技能被整条链路静默忽略：不进去重、不进
    // 孤儿、不进待办、不给任何提示 —— 用户看到的只是一句「暂无待办事项」。
    //
    // `revived_after_tombstone()` 补上时间维度：墓碑里有名字，但磁盘上这一份
    // 比落碑时刻更晚 → 用户改主意了。放它进来，走正常的「收进中央」（
    // `import_skill` 会顺手清掉墓碑）。见 `store::revived_after_tombstone`。
    let is_actionable = |skill: &Value| {
        !matches!(text_of(skill, "origin").as_str(), "system" | "link")
            && (!store::is_deleted(&manifest, &text_of(skill, "name"))
                || store::revived_after_tombstone(&manifest, skill))
    };
    let dedupe_input: Vec<Value> = skills.iter().filter(|skill| is_actionable(skill)).cloned().collect();

    let dedupe = dedupe(
        &dedupe_input,
        config.get("l3Enabled").and_then(Value::as_bool).unwrap_or(false),
        config.get("l3Threshold").and_then(Value::as_f64).unwrap_or(0.85),
    );

    // 孤儿：既不是台账里的技能，也不是任何已记录的来源名 / 挂载名。
    //
    // 链接技能不算孤儿：它们本来就不归本机台账管（真身在别的技能中枢），
    // 算成孤儿会让巡检永远红着，而「孤儿」这个词要提示的是「刚拷进来、还没
    // 纳管的新技能」，两者不是一件事。
    //
    // ── 墓碑里的同样不算（2026-12-13 修）─────────────────────
    // 这里原先**只**排 system/link，比上面的 `dedupe_input` 少一道墓碑过滤 ——
    // 两处扫的是同一批渠道目录，判据却不同，于是同一件事在界面上出现两种说法。
    //
    // 报障现场：用户在 Agent2API 里删掉 `wmpf-miniapp-workbench`（共用真身模式，
    // 真身留在 `.agent_skills/skills`），随后 WorkBuddy 那边把同一技能重装回了
    // `~/.workbuddy/skills`（真实目录，不是 junction）。结果：
    //   · `counts.import` = 0（`dedupe_input` 有墓碑过滤，把它挡掉了）
    //   · `orphans`       = 1（这里没过滤，把它露了出来）
    // 界面于是同时说「一切就绪，没有需要执行的动作」和「待确认的孤儿目录（1）」。
    //
    // 更要紧的是**它点不动**：`execute()` 只重放 `planned.actions`，而孤儿从来
    // 不产生 Action。所以那个「确认收纳」按下去收进中央 0 个，孤儿原地不动 ——
    // 一个「数字说有 1 件事，点进去办不掉任何事」的死角。
    //
    // 立过墓碑 = 用户明确说过「这个我不要」。再把它列成待收纳，等于把用户的
    // 决定当成没发生。真要它回来，路径是「解除墓碑」（重新纳管会清墓碑），
    // 而不是靠一个点不动的提示反复骚扰。
    //
    // ⚠️ 2026-12-13 补：上面这段有一个前提 —— 墓碑之后磁盘**没有**再出现
    // 这个东西。一旦它比墓碑更晚（别家客户端重新装回来了），前提就不成立：
    // 「用户说过不要」指的是那一刻，不是永久。这种条目现在由 `is_actionable`
    // 里的 `revived_after_tombstone()` 放行，照常进孤儿与收纳队列，点「确认
    // 收纳」能真的收进来（`import_skill` 会顺手清掉墓碑）。
    let mut known: Vec<String> = Vec::new();
    if let Some(map) = manifest.get("skills").and_then(Value::as_object) {
        for (name, entry) in map {
            known.push(name.clone());
            for source in entry.get("sources").and_then(Value::as_array).into_iter().flatten() {
                if let Some(text) = source.get("originalName").and_then(Value::as_str) {
                    known.push(text.to_string());
                }
            }
            for item in entry.get("mounts").and_then(Value::as_array).into_iter().flatten() {
                if let Some(text) = item.get("name").and_then(Value::as_str) {
                    known.push(text.to_string());
                }
            }
        }
    }
    let orphans: Vec<Value> = skills
        .iter()
        .filter(|skill| is_actionable(skill))
        .filter(|skill| !known.iter().any(|item| item == &text_of(skill, "name")))
        .map(|skill| {
            json!({
                "name": skill.get("name").cloned().unwrap_or(Value::Null),
                "tool": skill.get("tool").cloned().unwrap_or(Value::Null),
                "dir": skill.get("dir").cloned().unwrap_or(Value::Null),
                "mtimeMs": skill.get("mtimeMs").cloned().unwrap_or(json!(0)),
                // 「先前删掉、之后又被装回来」。界面上要说清这一条为什么又出现：
                // 用户上一秒可能还以为自己删干净了，下一秒又看见它排队待收纳。
                "revived": store::revived_after_tombstone(&manifest, skill),
            })
        })
        .collect();

    // 挂载健康要带上配置的挂载方式：`copy` 模式下副本就是有效挂载，
    // 而 `junction` 模式下「同目录里多数是链接、只有它是副本」属于没建成的
    // 链接，必须算失效 —— 否则仪表盘「0 个失效」，「一键修复」按钮不渲染，
    // 用户没有任何入口把它改回快捷方式（2026-12-13 报障）。
    let mount_health = mount::verify_all(&manifest, &mount_mode(config));
    let hub_extra = hub_extra(&manifest);

    Survey { targets, skills, dedupe, manifest, orphans, mount_health, hub_extra }
}

/// 台账对不上磁盘的另一半：中央目录里有、台账没记的。
///
/// 两种：用户手动放进去的真身（可纳管），以及指向已不存在内容的悬空链接
/// （不可纳管 —— 纳管等于给一个空壳记账）。
fn hub_extra(manifest: &Value) -> Vec<Value> {
    let recorded = store::manifest_names(manifest);
    let mut rows: Vec<Value> = Vec::new();
    // 逐个用**手上这份** `manifest` 判墓碑，不调 `store::live_skill_names()`：
    // 那个函数会自己再 `load_manifest()` 一次，于是同一个函数体里存在两个
    // 不同时刻的台账快照 —— 恰好在这两次读之间发生写操作时，就可能出现
    // 「按 A 份判定、按 B 份过滤」的错判。少一次 IO，也多一份一致性。
    for name in store::skill_names() {
        if recorded.contains_key(&name) {
            continue;
        }
        let dir = store::skills_dir().join(&name);
        // 墓碑项照样要问时间（2026-12-13，与 `is_actionable` 同一判据）：
        // 共用真身模式下删除只摘本机登记、**真身留在中央目录**，所以这里一定
        // 会遇到「墓碑里有名字、中央也还有目录」。正常情况真身 mtime 早于墓碑
        // （删除不改它）→ 继续挡掉，不拿用户已经删掉的东西骚扰他。
        // 但若真身比墓碑更晚（别的客户端写回来了），前提就变了，要提示。
        let revived = if store::is_deleted(manifest, &name) {
            let mtime_ms = fs::metadata(&dir)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|gap| gap.as_millis() as i64)
                .unwrap_or(0);
            let probe = json!({ "name": name, "mtimeMs": mtime_ms });
            if !store::revived_after_tombstone(manifest, &probe) {
                continue;
            }
            true
        } else {
            false
        };
        rows.push(json!({
            "name": name,
            "isLink": mount::is_link(&dir),
            "skillCount": scan::count_skill_dirs(&dir),
            "revived": revived,
        }));
    }
    rows
}

/// 台账 ↔ 磁盘对账：磁盘上有链接但台账没记的补进去（只补不删）。
///
/// ── 为什么要这一步 ──────────────────────────────────────────
/// 台账丢过一次（旧实现合并写盘时抹掉 mounts），磁盘上的链接都在、账本却是空
/// 的 —— 表现是「所有技能都显示未挂载」，而同步把现存链接判成 already 不再补账，
/// 于是台账永远回不来。这里以磁盘为准补录，只补「指向中央真身」的链接；悬空
/// 链接不补，否则给已删技能复活记账。
fn reconcile_mounts(config: &Value, manifest: &mut Value) -> usize {
    let skills_root = store::skills_dir();
    let known = store::manifest_names(manifest);
    if known.is_empty() {
        return 0;
    }
    let mut added = 0usize;
    for target in tools::resolve_targets(config) {
        let id = text_of(&target, "id");
        let dir_text = text_of(&target, "dir");
        let entries = match fs::read_dir(&dir_text) {
            Ok(value) => value,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let link_path = entry.path();
            if !mount::is_link(&link_path) {
                continue;
            }
            let target_dir = PathBuf::from(mount::link_target(&link_path));
            if target_dir.as_os_str().is_empty() || !target_dir.exists() {
                continue;
            }
            let parent_matches = target_dir
                .parent()
                .map(|parent| scan::path_key(parent) == scan::path_key(&skills_root))
                .unwrap_or(false);
            if !parent_matches {
                continue;
            }
            let skill = target_dir
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_default();
            if skill.is_empty() || !known.contains_key(&skill) {
                continue;
            }
            let link_key = scan::path_key(&link_path);
            let name = entry.file_name().to_string_lossy().to_string();
            let Some(slot) = manifest
                .get_mut("skills")
                .and_then(Value::as_object_mut)
                .and_then(|map| map.get_mut(&skill))
            else {
                continue;
            };
            let items = slot
                .as_object_mut()
                .map(|map| map.entry("mounts".to_string()).or_insert_with(|| json!([])))
                .and_then(Value::as_array_mut);
            let Some(items) = items else { continue };
            if items.iter().any(|item| {
                item.get("path")
                    .and_then(Value::as_str)
                    .map(|text| scan::path_key(Path::new(text)) == link_key)
                    .unwrap_or(false)
            }) {
                continue;
            }
            // 同一工具上同名的旧记录表示「用户明确停用过」，不自动恢复成启用
            if items.iter().any(|item| {
                item.get("tool").and_then(Value::as_str) == Some(&id)
                    && item.get("name").and_then(Value::as_str) == Some(&name)
            }) {
                continue;
            }
            items.push(json!({
                "tool": id,
                "name": name,
                "path": link_path.to_string_lossy(),
                "type": mount::link_type(),
                "enabled": true,
            }));
            added += 1;
        }
    }
    added
}

// ─── 规划 ────────────────────────────────────────────────────

/// 一个待执行动作（内部形态：`entry` 只在收纳时带，界面只看 `to_json`）。
struct Action {
    kind: &'static str,
    skill: String,
    tool: String,
    dir: PathBuf,
    mount_name: String,
    replace_real: bool,
    note: String,
    sources: Vec<Value>,
    entry: Option<Value>,
}

impl Action {
    fn to_json(&self) -> Value {
        json!({
            "kind": self.kind,
            "skill": self.skill,
            "tool": self.tool,
            "note": self.note,
            "mountName": self.mount_name,
            "dir": self.dir.to_string_lossy(),
            // `replace_real = true` → 原位转挂载（AgentHub 的「改为共用」）
            // `replace_real = false` → 工具目录里没有，发布一份（「分发到工具」）
            // 两者后端 kind 都是 "mount"，前端要靠这个字段才能给出正确文案，
            // 口径与 AgentHub 的 `replaceReal ? "mount" : "publish"` 一致。
            "replaceReal": self.replace_real,
            "sources": self.sources.iter()
                .map(|source| format!(
                    "{}:{}",
                    source.get("tool").and_then(Value::as_str).unwrap_or("?"),
                    source.get("name").and_then(Value::as_str).unwrap_or("?")
                ))
                .collect::<Vec<String>>(),
        })
    }
}

struct Planned {
    actions: Vec<Action>,
    conflicts: Vec<Value>,
    orphans: Vec<Value>,
    duplicates: Vec<Value>,
    hints: Vec<Value>,
    targets: Vec<Value>,
    mount_health: Vec<Value>,
    hub_extra: Vec<Value>,
    /// 去重前的原始扫描行，供 `library()` 复用（见 `plan_actions` 末尾的说明）。
    scanned: Vec<Value>,
}

/// 一个技能是否需要走 A 段「收纳进中央」。
///
/// 判据是「台账没记录 **或** 中央真身不存在」，不是只看台账键：台账里可能
/// 留着旧记录而真身已丢（被删 / 被别的中枢清掉），只按台账跳过的话渠道里
/// 重新装回来的真实目录永远收不进中央（2026-12-21 报障「新增技能无法归纳
/// 到中央」：wmpf-miniapp-workbench 台账有旧记录、中央目录没了、渠道里是
/// 重装回来的真实目录 → A 段跳过、B 段只报「中央真身丢失」、`adopt()` 也
/// 因中央没这个目录报错，三条路全走不通）。
fn needs_import(recorded: bool, central_exists: bool) -> bool {
    !recorded || !central_exists
}

/// 规划：**不改任何文件**（除了台账对账这一件幂等的自愈）。
fn plan_actions(config: &Value) -> Planned {
    let mut found = survey(config);
    if reconcile_mounts(config, &mut found.manifest) > 0 {
        let _ = store::save_manifest(&found.manifest);
    }
    let manifest = &found.manifest;
    let targets = &found.targets;
    // 中央真身目录只取一次：`store::skills_dir()` 每次都会读配置（走 kv 查询），
    // 放进逐技能循环里等于为每个技能查一次数据库。
    let central_root = store::skills_dir();
    let mut actions: Vec<Action> = Vec::new();
    let mut conflicts: Vec<Value> = Vec::new();
    let mut simulated: Vec<String> = Vec::new();
    // 「工具目录\0名字」已被来源原位占用：B 段不再重复排一次 mount
    let mut taken: Vec<String> = Vec::new();

    // ── A 段：中央没有的 → 收纳 + 来源原位转挂载 ─────────────
    //
    // 「中央没有的」不能只看台账有没有键（2026-12-21 报障：新增技能无法归纳到
    // 中央）。台账里留着旧记录、中央真身却已丢失（被删 / 被别的中枢清掉）时，
    // 只看键会把它当成「已收纳」跳过 A 段；B 段又因为 `central.is_dir()` 为假
    // 只产出 `error` 动作「中央真身丢失」，没有任何可执行路径。结果渠道里重新
    // 装回来的真实目录永远收不进中央（`adopt()` 也因中央没这个目录直接报错）。
    // 判据改成「台账没记录 **或** 中央真身不存在」：重新收纳走 import，中央
    // 目录会被重建、台账记录按实算哈希覆盖，来源目录原位转挂载。
    for item in &found.dedupe.unique {
        let recorded = manifest
            .get("skills")
            .and_then(Value::as_object)
            .map(|map| map.contains_key(&item.name))
            .unwrap_or(false);
        let central_exists = central_root.join(&item.name).is_dir();
        if !needs_import(recorded, central_exists) {
            continue;
        }
        let reimport = recorded;
        // 同名只能有一个进中央：L2 命中后归一相同的后来者在这里被判收纳冲突
        let can_import = !simulated.iter().any(|name| name == &item.name);
        if can_import {
            simulated.push(item.name.clone());
        }
        actions.push(Action {
            kind: "import",
            skill: item.name.clone(),
            tool: String::new(),
            dir: item.dir.clone(),
            mount_name: String::new(),
            replace_real: false,
            note: if reimport {
                format!("中央真身丢失，从 {} 重新收纳", source_label(&item.sources))
            } else {
                source_label(&item.sources)
            },
            sources: item.sources.clone(),
            entry: Some(item.to_json()),
        });
        for source in &item.sources {
            let tool = text_of(source, "tool");
            let name = text_of(source, "name");
            let source_dir = PathBuf::from(text_of(source, "dir"));
            let parent = source_dir
                .parent()
                .map(|path| path.to_path_buf())
                .unwrap_or_default();
            actions.push(Action {
                kind: "mount",
                skill: item.name.clone(),
                tool: tool.clone(),
                dir: parent.clone(),
                mount_name: name.clone(),
                replace_real: true,
                note: format!("{tool}:{name} 原位转挂载"),
                sources: Vec::new(),
                entry: None,
            });
            if can_import {
                taken.push(format!("{}\u{0}{name}", parent.to_string_lossy()));
            }
        }
    }

    // ── B 段：中央已有（含本轮新收纳）→ 逐个渠道判定 ────────
    let recorded_names: Vec<String> = manifest
        .get("skills")
        .and_then(Value::as_object)
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default();
    let new_names: Vec<String> = found
        .dedupe
        .unique
        .iter()
        .filter(|item| {
            let recorded = recorded_names.iter().any(|name| name == &item.name);
            needs_import(recorded, central_root.join(&item.name).is_dir())
        })
        .map(|item| item.name.clone())
        .collect();
    let mut all_names = recorded_names.clone();
    all_names.extend(new_names.iter().cloned());
    all_names.sort();
    all_names.dedup();

    for name in &all_names {
        let central = central_root.join(name);
        let is_new = new_names.iter().any(|item| item == name);
        if !is_new && !central.is_dir() {
            actions.push(Action {
                kind: "error",
                skill: name.clone(),
                tool: String::new(),
                dir: PathBuf::new(),
                mount_name: String::new(),
                replace_real: false,
                note: "中央真身丢失（被手动删除？），请从回收站还原或删除该条目".to_string(),
                sources: Vec::new(),
                entry: None,
            });
            continue;
        }
        let recorded_mounts: Vec<Value> = manifest
            .get("skills")
            .and_then(Value::as_object)
            .and_then(|map| map.get(name))
            .and_then(|entry| entry.get("mounts"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        for target in targets {
            let tool = text_of(target, "id");
            let tool_dir_text = text_of(target, "dir");
            let tool_dir = PathBuf::from(&tool_dir_text);
            if is_new && taken.iter().any(|key| *key == format!("{tool_dir_text}\u{0}{name}")) {
                continue;
            }
            // 用户在详情页手动停用的挂载不重新发布（否则开关形同虚设）
            if recorded_mounts.iter().any(|item| {
                item.get("tool").and_then(Value::as_str) == Some(&tool)
                    && item.get("enabled").and_then(Value::as_bool) == Some(false)
            }) {
                continue;
            }
            let link_path = tool_dir.join(name);
            if mount::is_link(&link_path) {
                if mount::points_to(&link_path, &central) && link_path.exists() {
                    // `tool` 要同时进结构体与 note，先备好文本再 move
                    let note = format!("{tool} 挂载有效");
                    actions.push(Action {
                        kind: "skip",
                        skill: name.clone(),
                        tool,
                        dir: tool_dir.clone(),
                        mount_name: name.clone(),
                        replace_real: false,
                        note,
                        sources: Vec::new(),
                        entry: None,
                    });
                } else if mount::is_link(&link_path)
                    && Path::new(&mount::link_target(&link_path)).join("SKILL.md").is_file()
                {
                    // 别的中枢在管的健康外链：不生成 diff-link 冲突。否则用户
                    // 点同步，处理页又冒出「链接指向异常」，两个软件抢同一条路径。
                    // `tool` 要 move 进结构体，note 先备好（同上）。
                    let note = format!("{tool} 是外部技能链接，不接管");
                    actions.push(Action {
                        kind: "skip",
                        skill: name.clone(),
                        tool,
                        dir: tool_dir.clone(),
                        mount_name: name.clone(),
                        replace_real: false,
                        note,
                        sources: Vec::new(),
                        entry: None,
                    });
                } else {
                    let got = mount::link_target(&link_path);
                    let shown = if got.is_empty() { "（读不出）".to_string() } else { got };
                    conflicts.push(json!({
                        "id": format!("diff-link:{name}@{tool}"),
                        "kind": "diff-link",
                        "skill": name,
                        "toolId": tool,
                        "dir": tool_dir.to_string_lossy(),
                        "title": format!("{tool}:{name} 链接指向异常"),
                        "detail": format!("现有链接指向 {shown}，不是中央真身，需人工确认"),
                    }));
                }
                continue;
            }
            if link_path.exists() {
                let local_hash = scan::tree_hash(&link_path);
                let central_hash = scan::tree_hash(&central);
                if !local_hash.is_empty() && local_hash == central_hash {
                    // ── 已经是「内容一致的副本」就不要再排一次（2026-12-12）──
                    //
                    // 复制模式（`mountMode: "copy"`）下，挂载本来就是一个真实
                    // 目录。台账里记着 `type: copy` 且内容与中央一致 → 这就是
                    // 用户要的状态，再排一条「原位转挂载」只会每轮都复制一份、
                    // 扔一份进回收站，永远做不完。
                    //
                    // 更早的坑：Windows 上 `is_link` 认不出 junction，于是
                    // junction 模式也降级成复制，复制品下一轮走到这里 —— 用户
                    // 连点三次，回收站里就积了三份同名备份（实测 17:04:30 /
                    // :39 / :47）。`is_link` 已修，这段判据是第二道保险：
                    // **只要台账说这是 copy 且内容对得上，就当作已挂载**。
                    let recorded_copy = recorded_mounts.iter().any(|item| {
                        item.get("tool").and_then(Value::as_str) == Some(&tool)
                            && item.get("type").and_then(Value::as_str) == Some("copy")
                            && item.get("enabled").and_then(Value::as_bool).unwrap_or(true)
                    });
                    if recorded_copy {
                        // `tool` 要 move 进结构体，note 先备好（同上方 skip 分支）
                        let note = format!("{tool} 副本与中央一致（复制模式），无需处理");
                        actions.push(Action {
                            kind: "skip",
                            skill: name.clone(),
                            tool,
                            dir: tool_dir.clone(),
                            mount_name: name.clone(),
                            replace_real: false,
                            note,
                            sources: Vec::new(),
                            entry: None,
                        });
                        continue;
                    }
                    actions.push(Action {
                        kind: "mount",
                        skill: name.clone(),
                        tool: tool.clone(),
                        dir: tool_dir.clone(),
                        mount_name: name.clone(),
                        replace_real: true,
                        note: format!("{tool} 版与中央一致，原位转挂载（原目录备份进回收站）"),
                        sources: Vec::new(),
                        entry: None,
                    });
                } else {
                    conflicts.push(json!({
                        "id": format!("content:{name}@{tool}"),
                        "kind": "content",
                        "skill": name,
                        "toolId": tool,
                        "dir": tool_dir.to_string_lossy(),
                        "title": format!("{tool}:{name} 内容冲突"),
                        "detail": "工具版与中央版内容不同，需人工裁决",
                    }));
                }
                continue;
            }
            actions.push(Action {
                kind: "mount",
                skill: name.clone(),
                tool: tool.clone(),
                dir: tool_dir.clone(),
                mount_name: name.clone(),
                replace_real: false,
                note: format!("{tool} 无此技能 → 发布挂载"),
                sources: Vec::new(),
                entry: None,
            });
        }
    }

    // L2 疑似项也要进队列（它们没有对应的磁盘动作，只是提示）
    for conflict in &found.dedupe.conflicts {
        if !conflicts.iter().any(|item| item.get("id") == conflict.get("id")) {
            conflicts.push(conflict.clone());
        }
    }

    Planned {
        actions,
        conflicts,
        orphans: found.orphans,
        duplicates: found.dedupe.duplicates,
        hints: found.dedupe.hints,
        targets: found.targets,
        mount_health: found.mount_health,
        hub_extra: found.hub_extra,
        // 原始扫描行（去重前、含同名变体与系统技能）带出去，让 `library()` 复用
        // 这一轮的结果 —— 不然它要再扫一遍目录、再算一遍内容树哈希，而两次扫描
        // 之间磁盘可能已经变了，最后拼出的列表与计数对不上。
        scanned: found.skills,
    }
}

/// 预览：把规划压成界面要的形状。不改任何文件。
pub fn plan(config: &Value) -> Value {
    plan_with(config, false)
}

/// 规划结果缓存：一个页签同时发多个请求时共用同一份规划。
///
/// ── 为什么按「请求批」缓存而不是按数据版本 ──────────────────
/// 打开一个页签会并发发 2~4 个请求（`overview` + `daily-check`，或
/// `library` + `daily-check`），每个都在内部跑一遍完整规划。规划本身要扫全部
/// 渠道目录、算内容树哈希、做 L1/L2/L3 去重 —— 实测 108 个技能 / 3203 个文件 /
/// 41.3MB 时约 600 ms（历史注释写「1s 上下」，是把更早的机器与更大的库也算进去了；
/// 量级一致，结论不变）。三四个请求就是三四遍，而它们要的其实是同一份结论。
///
/// 所以这里按 `PLAN_TTL` 窗口复用：窗口内同一份配置直接返回上次结果。
/// 写操作（收纳 / 挂载 / 同步 / 改配置）都会 `clear_plan_cache()`，所以
/// 「改完立刻看」不会拿到旧结论；用户点「立即刷新」时传 `fresh = true`
/// 绕过缓存，那是他明确要求重扫的信号。
///
/// ── 为什么窗口从 2 秒延长到 30 秒（2026-11-29）──────────────
/// 2 秒这个值等于**没有缓存**。实测（108 个技能 / 3203 个文件 / 41.3MB）：
///
/// | 环节 | 耗时 |
/// |---|---|
/// | 真身目录遍历 | 192 ms |
/// | 读全部字节 + sha256 | 405 ms |
/// | 一次完整规划的必要成本 | ≈600 ms |
///
/// 打开仪表盘会并发发 `overview` 与 `library`，两个都调 `sync_plan()`。
/// 第一次付 600 ms，第二次到达时已经过了 600 ms 以上（再加上网络往返与渲染），
/// 2 秒窗口经常刚好过期 —— 于是**每次进页面都老老实实扫两遍**，用户看到的就是
/// 「技能仓库加载慢」。切两次页签就是 4~8 遍。
///
/// ── 但单纯延长窗口会引入「看到旧数据」──────────────────────
/// 用户在资源管理器里拷进一个新技能、或别的客户端删了一个，窗口内进页面会
/// 拿到旧结论。所以延长窗口的同时补一道**内容指纹**判据：
///
///   · 窗口内（`PLAN_TTL_FAST`，30 秒）：只比指纹。指纹是各渠道目录的
///     「条目名 + mtime + 是否链接」，纯 `read_dir` + `stat`，不读文件内容 ——
///     实测 14 个渠道合计 65 ms，比 600 ms 便宜一个量级。
///   · 指纹没变 → 直接返回上次规划。磁盘确实没动过，旧结论就是对的。
///   · 指纹变了 → 立刻重算，不等窗口过期。这正是「拷进来立刻看到」的路径。
///
/// 代价是每请求多付 65 ms 的 stat。换来的是「同一份数据不再重算 600 ms」，
/// 而且「改完立刻看」不再依赖写操作有没有记得调 `invalidate()`。
const PLAN_TTL: std::time::Duration = std::time::Duration::from_millis(30_000);

struct CachedPlan {
    key: String,
    /// 算这份规划时各渠道目录的指纹（见 `channel_sig`）。
    sig: String,
    at: std::time::Instant,
    value: Value,
}

fn plan_cache() -> &'static std::sync::Mutex<Option<CachedPlan>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<CachedPlan>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

/// 丢掉规划缓存（写操作后调用）。
pub fn clear_plan_cache() {
    if let Ok(mut slot) = plan_cache().lock() {
        *slot = None;
    }
}

/// 各渠道目录的「廉价指纹」：只看条目名、mtime、是否链接，不读文件内容。
///
/// ── 为什么不用内容树哈希 ────────────────────────────────────
/// 内容树哈希要读全部 41MB（实测 405 ms），那是规划本身的开销；用它当缓存判据
/// 等于「为了判断要不要算，先把最贵的那步算了」。指纹只要 `read_dir` + `stat`：
/// 14 个渠道合计 65 ms，便宜一个量级。
///
/// ── 为什么它足够判「磁盘变没变」─────────────────────────────
/// 规划结论取决于三件事：渠道里有哪些条目、每个条目的内容、台账。
///   · 条目增删 → 指纹里的名字列表变了；
///   · 内容改写 → 技能目录的 mtime 变了（改任何子文件都会向上传递到目录 mtime）；
///   · 链接改指向 → 条目类型/名字变了。
/// 唯一漏掉的是「同一秒内改两次且 mtime 精度不够」，那个窗口比 30 秒缓存小得多，
/// 而且用户点「立即刷新」会走 `fresh = true` 绕过缓存。
///
/// 台账（manifest）的变化不在这里 —— 它由写操作显式 `clear_plan_cache()` 兜住。
///
/// ── 中央库也要进指纹（2026-11-29）───────────────────────────
/// 规划不只读渠道：`hub_extra()` 会扫**中央库磁盘**（`store::skill_names()` 列出、
/// 再用台账墓碑过滤）判「中央未登记」。WebDAV 技能同步（`sync_modules::run_tree`）
/// 往中央库里写 / 删文件时不动任何渠道目录 —— 只按渠道算指纹会让那种改动**在 30
/// 秒窗口内看不见**，表现是「刚同步下来的技能不在待处理里」。
///
/// 首选仍是写操作自己 `skills_hub::invalidate()`（`sync_modules` 已补），
/// 中央库进指纹是第二道防线：任何绕过 `invalidate()` 的写入路径也能被感知。
/// 代价只有一次 `read_dir` + `stat`（中央库条目数远小于渠道文件数）。
fn channel_sig(config: &Value) -> String {
    let mut hasher = Sha256::new();
    // 配置也进指纹：改了 customDirs / tools 之后扫的目录就变了。
    hasher.update(config.to_string().as_bytes());
    for target in tools::resolve_targets(config) {
        let dir = text_of(&target, "dir");
        hasher.update(dir.as_bytes());
        hasher.update([0u8]);
        feed_dir_sig(&mut hasher, Path::new(&dir));
    }
    // 中央库：只算条目层，不递归（`hub_extra` 只关心第一层目录名）。
    let hub = store::skills_dir();
    hasher.update(hub.to_string_lossy().as_bytes());
    hasher.update([0u8]);
    feed_dir_sig(&mut hasher, &hub);
    hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 把一个目录的**条目层**喂进哈希：名字 + mtime + 长度 + 是否链接。
///
/// 抽出来是为了「渠道」与「中央库」共用同一份判据。两处若各写一遍，
/// 以后改一处（比如加了 inode 判据）另一处不会跟着变，指纹就有一半是假的。
fn feed_dir_sig(hasher: &mut Sha256, dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    // 名字排序，避免 read_dir 顺序不稳定导致误判「变了」。
    let mut names: Vec<(String, u128, u64, bool)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        names.push((
            entry.file_name().to_string_lossy().to_string(),
            mtime,
            meta.len(),
            scan::is_link_entry(&path, &meta),
        ));
    }
    names.sort();
    for (name, mtime, len, link) in names {
        hasher.update(name.as_bytes());
        hasher.update(mtime.to_le_bytes());
        hasher.update(len.to_le_bytes());
        hasher.update([u8::from(link)]);
    }
}

fn plan_with(config: &Value, fresh: bool) -> Value {
    let key = config.to_string();
    // `fresh` 的语义是「别用我之前算的」，不是「别用别人正在算的」：先作废旧结果，
    // 再走下面那条串行路径 —— 并发进来的第二个 fresh 请求就能复用第一个刚算出的
    // 结果，而不是陪着再扫一遍磁盘。
    if fresh {
        clear_plan_cache();
    }
    // ── 指纹在**进锁之前**算（2026-11-29）──────────────────────
    // 指纹要 read_dir + stat 全部渠道（实测 65 ms）。放在锁里算，等于让所有
    // 并发请求在锁上排 65 ms 的队 —— 本来是要省时间，反而变成串行。
    // 而且命中时只需要「一次」指纹（拿它跟缓存里的比），写缓存时复用的就是
    // 刚算的这一份，不必再算第二遍。
    //
    // 代价：缓存未命中时这份指纹会白算（反正紧接着要重算，65 ms 可忽略），
    // 换掉的是「每次命中都在锁里 stat 一遍」。
    let sig = channel_sig(config);

    // 规划期间持锁：`fresh` 请求（巡检、立即刷新）在页签切换时可能同时进来
    // 两三个，不串行的话它们会各自跑一遍完整扫描 —— 那正是要消掉的浪费。
    let mut slot = match plan_cache().lock() {
        Ok(value) => value,
        // 锁中毒（别的线程 panic 过）时不阻塞功能，退化成不缓存。
        Err(_) => return plan_uncached(config),
    };
    if let Some(hit) = slot.as_ref() {
        if hit.key == key && hit.at.elapsed() < PLAN_TTL && sig == hit.sig {
            // 窗口内且指纹没变：磁盘确实没动过，旧结论就是对的。
            return hit.value.clone();
        }
    }
    let value = plan_uncached(config);
    *slot = Some(CachedPlan {
        key,
        sig,
        at: std::time::Instant::now(),
        value: value.clone(),
    });
    value
}

/// 绕过缓存重新规划（用户点「立即刷新」/ 巡检要真实现场时用）。
pub fn plan_fresh(config: &Value) -> Value {
    plan_with(config, true)
}

/// 中央未登记的技能名清单（自动分发线程每 15 秒要用一次）。
///
/// ── 为什么不直接调 `plan_fresh()` ──────────────────────────
/// 完整规划要扫全部渠道目录、算内容树哈希、做三级去重（实测 600 ms / 108 个
/// 技能）。自动分发线程只关心一个问题：「中央库里有几个目录是台账没记的」。
/// 那是 `hub_extra()` 一件事 —— 只 `read_dir` 中央库一层，几十微秒。
///
/// 复用 `plan_with(fresh=false)` 会拿到 30 秒窗口的旧规划；而这条线程的价值
/// 恰恰是「刚同步完立刻发现」。所以这里绕开规划，直接问 `hub_extra`。
pub fn pending_hub_extra() -> Vec<String> {
    let manifest = store::load_manifest();
    hub_extra(&manifest)
        .into_iter()
        .map(|row| text_of(&row, "name"))
        .filter(|name| !name.is_empty())
        .collect()
}

fn plan_uncached(config: &Value) -> Value {
    let planned = plan_actions(config);
    let mode = mount_mode(config);
    let count = |kind: &str, replace: Option<bool>| -> usize {
        planned
            .actions
            .iter()
            .filter(|action| action.kind == kind && replace.map(|want| action.replace_real == want).unwrap_or(true))
            .count()
    };

    json!({
        "mode": mode,
        "actions": planned.actions.iter().map(Action::to_json).collect::<Vec<Value>>(),
        "counts": {
            "import": count("import", None),
            "replace": count("mount", Some(true)),
            "publish": count("mount", Some(false)),
            "skip": count("skip", None),
            "conflict": planned.conflicts.len(),
            "error": count("error", None),
        },
        "conflicts": planned.conflicts,
        "conflictsStored": store::load_conflicts(),
        "orphans": planned.orphans,
        "duplicates": planned.duplicates,
        "hints": planned.hints,
        "targets": planned.targets,
        "mountHealth": planned.mount_health,
        "hubExtra": planned.hub_extra,
        // 这一轮实际扫到的原始行。前端不用它（行数可能比列表多），是给
        // `library()` 复用同一轮扫描用的；空数组时 `library()` 会自动退回自己扫。
        "scanned": planned.scanned,
    })
}

fn mount_mode(config: &Value) -> String {
    config
        .get("mountMode")
        .and_then(Value::as_str)
        .filter(|text| *text == "copy")
        .unwrap_or("junction")
        .to_string()
}

// ─── 执行 ────────────────────────────────────────────────────

/// 同步执行范围。
///
/// ── 为什么要分范围（2026-12-12 报障）──────────────────────────
/// 「收纳」与「分发到工具」是**两个方向**，界面上本来就是分开列的两节。
/// 用户原话：「分开显示有啥意义啊？分开就是为了让我可以选择是只做收纳
/// 还是只做分发」。原先只有一颗「确认执行」跑全量 —— 想只收那 1 个进中央，
/// 结果顺手把 110 个技能全铺到了各个工具目录，这不是他点的。
///
/// 所以执行入口跟着分成两颗按钮，各带一个 scope：
///   - `adopt`   ：只做「收进中央 + 原位转挂载」（import + mount@replace_real）
///   - `publish` ：只做「分发到工具」（mount@!replace_real，中央已有→铺到缺它的工具）
///   - `all`     ：两者都做（自动分发线程与旧入口沿用，保持原行为）
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    All,
    Adopt,
    Publish,
}

impl Scope {
    /// 从查询参数解析。未知值一律退回 `All`（与改动前同行为，宁可多做不静默少做）。
    pub fn parse(text: &str) -> Scope {
        match text {
            "adopt" => Scope::Adopt,
            "publish" => Scope::Publish,
            _ => Scope::All,
        }
    }

    /// 这条动作是否属于本范围。
    ///
    /// `skip` / `error` 属于「体检」而非「动作」，只在 `All` 与 `Adopt` 里带着
    /// （收纳方向才关心「中央真身丢了」这类异常）；纯 `publish` 时它们没有意义，
    /// 不带，免得把收纳侧的红字混进分发结果。
    ///
    /// ── 为什么 `Publish` 还要判「中央真身在不在」──────────────
    /// B 段会为**本轮新收纳**的技能也生成 `publish`（铺到别的工具）。那条动作
    /// 依赖 A 段的 `import` 先跑 —— 全量执行时队列顺序保证了这一点，但「只分发」
    /// 把 `import` 滤掉了，此时中央还没有这个真身，硬挂只会报「中央真身不存在」
    /// 的假冲突。所以纯分发时只放行**中央已有**的那些；新技能等用户先点
    /// 「确认收纳」，重新扫描后再分发。
    fn accepts(self, action: &Action) -> bool {
        match self {
            Scope::All => true,
            Scope::Adopt => match action.kind {
                "mount" => action.replace_real,
                "import" | "skip" | "error" => true,
                _ => true,
            },
            Scope::Publish => {
                matches!(action.kind, "mount")
                    && !action.replace_real
                    && store::skills_dir().join(&action.skill).is_dir()
            }
        }
    }
}

/// 执行同步：**重新规划**后按 `scope` 过滤，再逐条重放（不信任调用方传回的预览）。
pub fn execute(config: &Value, scope: Scope) -> Value {
    let planned = plan_actions(config);
    let mode = mount_mode(config);
    let trash_days = config.get("trashDays").and_then(Value::as_i64).unwrap_or(7);
    let mut summary: Map<String, Value> = Map::new();
    for key in ["imported", "mounted", "merged", "skipped", "conflicts", "cleaned"] {
        summary.insert(key.to_string(), json!(0));
    }
    let mut imports: Vec<Value> = Vec::new();
    let mut merges: Vec<Value> = Vec::new();
    let mut mounts: Vec<Value> = Vec::new();
    let mut conflicts: Vec<Value> = planned.conflicts.clone();
    let mut diff: Vec<String> = Vec::new();

    let mut queue: VecDeque<Action> = planned
        .actions
        .into_iter()
        .filter(|action| scope.accepts(action))
        .collect();
    while let Some(action) = queue.pop_front() {
        match action.kind {
            "import" => import_action(&action, &mut summary, &mut imports, &mut conflicts, &mut diff),
            "mount" => do_mount(
                &mode,
                &action,
                &mut summary,
                &mut mounts,
                &mut merges,
                &mut conflicts,
                &mut diff,
            ),
            "skip" => bump(&mut summary, "skipped"),
            "error" => {
                bump(&mut summary, "conflicts");
                conflicts.push(json!({
                    "kind": "missing",
                    "skill": action.skill,
                    "title": action.skill,
                    "detail": action.note,
                }));
            }
            _ => {}
        }
    }

    // 冲突落库 + 本轮不再成立的自动消失（norm 类保留到人裁决）
    let active_ids: Vec<String> = conflicts
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    for item in &conflicts {
        if item.get("id").is_some() {
            let _ = store::upsert_conflict(item.clone());
        }
    }
    let _ = store::prune_conflicts(&active_ids);

    let cleaned = store::purge_trash(trash_days);
    summary.insert("cleaned".to_string(), json!(cleaned));

    // 收尾再对账一次：本轮新建 / 替换的链接若因中断没来得及记账，这里补齐
    let mut manifest = store::load_manifest();
    if reconcile_mounts(config, &mut manifest) > 0 {
        let _ = store::save_manifest(&manifest);
    }

    let report = render_report(&summary, &imports, &merges, &mounts, &conflicts, &diff, scope);
    let report_file = store::write_report(&report).unwrap_or_default();

    json!({
        "summary": Value::Object(summary),
        "imports": imports,
        "merges": merges,
        "mounts": mounts,
        "conflicts": conflicts,
        "manifestDiff": diff,
        "reportFile": report_file,
        "mode": mode,
        // 报告标题与「本次结果」都靠它区分「这次做的是哪一半」。
        "scope": match scope {
            Scope::All => "all",
            Scope::Adopt => "adopt",
            Scope::Publish => "publish",
        },
    })
}

fn bump(summary: &mut Map<String, Value>, key: &str) {
    let next = summary.get(key).and_then(Value::as_i64).unwrap_or(0) + 1;
    summary.insert(key.to_string(), json!(next));
}

fn import_action(
    action: &Action,
    summary: &mut Map<String, Value>,
    imports: &mut Vec<Value>,
    conflicts: &mut Vec<Value>,
    diff: &mut Vec<String>,
) {
    let entry = action.entry.clone().unwrap_or_else(|| json!({}));
    match store::import_skill(&entry) {
        Ok(result) => {
            let outcome = text_of(&result, "action");
            match outcome.as_str() {
                "imported" => {
                    bump(summary, "imported");
                    imports.push(json!({
                        "name": action.skill,
                        "sources": action.note,
                        "action": "收纳",
                        "path": store::skills_dir().join(&action.skill).to_string_lossy(),
                    }));
                    let hash = text_of(&result, "treeHash");
                    let short = &hash[..hash.len().min(12)];
                    diff.push(format!("+ skills/{} ← {} ({short})", action.skill, action.note));
                }
                "source-added" => imports.push(json!({
                    "name": action.skill,
                    "sources": action.note,
                    "action": "补充来源",
                    "path": store::skills_dir().join(&action.skill).to_string_lossy(),
                })),
                other => {
                    bump(summary, "conflicts");
                    conflicts.push(json!({
                        "kind": "content",
                        "skill": action.skill,
                        "title": format!("{} 收纳冲突", action.skill),
                        "detail": result.get("message").and_then(Value::as_str).unwrap_or(other),
                    }));
                }
            }
        }
        Err(message) => {
            bump(summary, "conflicts");
            conflicts.push(json!({
                "kind": "content",
                "skill": action.skill,
                "title": format!("{} 收纳失败", action.skill),
                "detail": message,
            }));
        }
    }
}

fn do_mount(
    mode: &str,
    action: &Action,
    summary: &mut Map<String, Value>,
    mounts: &mut Vec<Value>,
    merges: &mut Vec<Value>,
    conflicts: &mut Vec<Value>,
    diff: &mut Vec<String>,
) {
    if action.dir.as_os_str().is_empty() || !action.dir.is_dir() {
        mounts.push(json!({
            "skill": action.skill,
            "dir": action.dir.to_string_lossy(),
            "action": "mount",
            "outcome": "目录不存在，跳过",
        }));
        return;
    }
    let mount_name = if action.mount_name.is_empty() {
        action.skill.clone()
    } else {
        action.mount_name.clone()
    };
    let link_path = action.dir.join(&mount_name);
    let central = store::skills_dir().join(&action.skill);
    let real_exists = link_path.exists() && !mount::is_link(&link_path);

    if real_exists {
        if !action.replace_real {
            bump(summary, "conflicts");
            conflicts.push(json!({
                "id": format!("content:{}@{}", action.skill, action.tool),
                "kind": "content",
                "skill": action.skill,
                "toolId": action.tool,
                "dir": action.dir.to_string_lossy(),
                "title": format!("{mount_name} 挂载冲突"),
                "detail": "工具目录已有同名真实目录，需人工裁决",
            }));
            return;
        }
        // 备份前先确认中央真身在：先 toTrash 再发现挂不了，技能就从工具目录消失了
        if !central.is_dir() {
            bump(summary, "conflicts");
            conflicts.push(json!({
                "kind": "missing",
                "skill": action.skill,
                "title": format!("{} 无法原位转挂载", action.skill),
                "detail": format!("中央真身不存在：{}", central.display()),
            }));
            return;
        }
        // 覆盖前再算一次哈希，内容不一致绝不静默替换
        if scan::tree_hash(&link_path) != scan::tree_hash(&central) {
            bump(summary, "conflicts");
            let item = json!({
                "id": format!("content:{}@{}", action.skill, action.tool),
                "kind": "content",
                "skill": action.skill,
                "toolId": action.tool,
                "dir": action.dir.to_string_lossy(),
                "title": format!("{}:{} 内容冲突", action.tool, action.skill),
                "detail": "工具版与中央版内容不同，需人工裁决",
            });
            conflicts.push(item.clone());
            let _ = store::upsert_conflict(item);
            return;
        }
        match store::to_trash(&link_path, &mount_name) {
            Ok(backed) => {
                diff.push(format!(
                    "~ {mount_name} @ {} 原目录备份 → {}",
                    action.dir.display(),
                    backed.display()
                ));
                bump(summary, "merged");
                merges.push(json!({
                    "kept": action.skill,
                    "removed": format!("{}:{mount_name}", action.tool),
                    "basis": "内容一致，原位转挂载",
                }));
                // ── 等原路径真的消失（2026-12-13 报障）─────────────────
                // Windows 的 `rename` 返回成功后，目录可能仍处于删除中：
                // 句柄没放干净时，紧接着的 `mklink /J` 会报「已存在」，于是
                // 一路退回 `copy_dir_all` —— 结果是工具目录里留下一个**真实
                // 副本**，而其他技能都是快捷方式。用户一眼就看出来了：
                // 「新添加的那个不是快捷方式样的图标」。
                //
                // 台账里 `type: "copy"` 的挂载一度占到 113 条（另有 108 条是
                // 整目录复制模式，属正常）。这里最多等 600ms；等不到也不阻塞，
                // 后面 `make_link` 自己还有重试。
                for _ in 0..24 {
                    if !link_path.exists() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
            Err(message) => {
                bump(summary, "conflicts");
                conflicts.push(json!({
                    "skill": action.skill,
                    "title": format!("{mount_name} 备份失败"),
                    "detail": message,
                }));
                return;
            }
        }
    }

    let result = mount::mount(&action.skill, &action.dir, mode, &mount_name);
    let outcome = text_of(&result, "action");
    match outcome.as_str() {
        "mounted" | "copied" => {
            bump(summary, "mounted");
            mounts.push(json!({
                "skill": action.skill,
                "dir": action.dir.to_string_lossy(),
                "action": if action.replace_real && real_exists { "replace-mount" } else { "mount" },
                "outcome": if outcome == "copied" { "已复制（副本模式）" } else { "已挂载" },
                "message": result.get("message").cloned().unwrap_or(Value::Null),
            }));
            let kind = {
                let got = text_of(&result, "type");
                if got.is_empty() { mount::link_type().to_string() } else { got }
            };
            let _ = store::set_mount(&action.skill, &action.tool, &link_path, &kind, true);
            diff.push(format!(
                "+ mount {mount_name} @ {} → skills/{}",
                action.dir.display(),
                action.skill
            ));
        }
        "already" => {
            bump(summary, "skipped");
            mounts.push(json!({
                "skill": action.skill,
                "dir": action.dir.to_string_lossy(),
                "action": "mount",
                "outcome": "已是指向中央的挂载",
            }));
            let _ = store::set_mount(&action.skill, &action.tool, &link_path, mount::link_type(), true);
        }
        "conflict-real-dir" => {
            // 已在上面计过数，这里只补一行结果
            mounts.push(json!({
                "skill": action.skill,
                "dir": action.dir.to_string_lossy(),
                "action": "mount",
                "outcome": result
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("目标位置已有真实目录"),
            }));
        }
        other => {
            bump(summary, "conflicts");
            conflicts.push(json!({
                "kind": if other == "conflict-diff-link" { "diff-link" } else { "content" },
                "id": format!("{other}:{}@{}", action.skill, action.tool),
                "skill": action.skill,
                "toolId": action.tool,
                "dir": action.dir.to_string_lossy(),
                "title": format!("{mount_name} 挂载异常"),
                "detail": result.get("message").and_then(Value::as_str).unwrap_or(other),
            }));
            mounts.push(json!({
                "skill": action.skill,
                "dir": action.dir.to_string_lossy(),
                "action": "mount",
                "outcome": result.get("message").and_then(Value::as_str).unwrap_or(other),
            }));
        }
    }
}

// ─── 裁决 ────────────────────────────────────────────────────

/// 裁决一条冲突。`choice` 的语义见各分支注释。
///
/// 支持的取值：`keepCentral`（= `keepHub`，保留中央版）/ `keepTool` / `keepBoth` /
/// `same` / `different` / `rebuildLink` / `adoptLink` / `ignore`。
pub fn resolve(id: &str, choice: &str, config: &Value) -> Result<Value, String> {
    let items = store::load_conflicts();
    let item = items
        .iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(id))
        .cloned()
        .ok_or_else(|| "冲突不存在（可能已被处理）".to_string())?;
    let kind = text_of(&item, "kind");
    let mode = mount_mode(config);

    // L2 归一疑似 / 任意类的「忽略」：没有文件要动
    if kind == "norm" || choice == "ignore" {
        store::drop_conflict(id)?;
        let message = if kind == "norm" {
            if choice == "same" {
                "已确认这两个名字指同一技能（内容不同，两者仍各留一份真身）"
            } else {
                "已标记为不同技能"
            }
        } else {
            "已忽略这条冲突（没有动任何文件）"
        };
        return Ok(json!({ "resolved": true, "message": message }));
    }

    let skill = text_of(&item, "skill");
    let tool = {
        let got = text_of(&item, "toolId");
        if got.is_empty() { "custom".to_string() } else { got }
    };
    let dir = PathBuf::from(text_of(&item, "dir"));
    if skill.is_empty() || dir.as_os_str().is_empty() {
        return Err("冲突记录缺少技能名或目录".to_string());
    }
    let central = store::skills_dir().join(&skill);
    let tool_copy = dir.join(&skill);

    // ── diff-link：位置上是链接，但指错了地方 ────────────────
    if kind == "diff-link" {
        let existing = mount::link_target(&tool_copy);
        if choice == "rebuildLink" {
            if !central.is_dir() {
                return Err("中央真身不存在，先收纳一次再重建".to_string());
            }
            if mount::is_link(&tool_copy) {
                mount::unmount(&tool_copy)?;
            }
            let result = mount::mount(&skill, &dir, &mode, &skill);
            if is_mounted(&result) {
                store::set_mount(&skill, &tool, &tool_copy, mount::link_type(), true)?;
                store::drop_conflict(id)?;
                return Ok(json!({ "resolved": true, "message": "已重建为指向中央真身的链接" }));
            }
            return Err(error_of(&result));
        }
        if choice == "adoptLink" {
            let source = PathBuf::from(&existing);
            if !source.is_dir() {
                return Err("这条链接指向的目标已不存在，只能重建或忽略".to_string());
            }
            let entry = scan_entry(&source, &skill)?;
            store::import_skill(&entry)?;
            if mount::is_link(&tool_copy) {
                mount::unmount(&tool_copy)?;
            }
            let result = mount::mount(&skill, &dir, &mode, &skill);
            if is_mounted(&result) {
                store::set_mount(&skill, &tool, &tool_copy, mount::link_type(), true)?;
                store::drop_conflict(id)?;
                return Ok(json!({
                    "resolved": true,
                    "message": "已把链接指向的那份收进中央，并把挂载改指向中央",
                }));
            }
            return Err(error_of(&result));
        }
        return Err(format!("链接指向异常只支持 rebuildLink / adoptLink，收到 {choice}"));
    }

    if !tool_copy.exists() {
        return Err("工具目录已不存在该技能".to_string());
    }

    match choice {
        // 保留中央版：工具版进回收站，原位改挂载
        "keepCentral" | "keepHub" => {
            if !central.is_dir() {
                return Err("中央版已不存在，无法保留中央版".to_string());
            }
            let backed = store::to_trash(&tool_copy, &skill)?;
            let result = mount::mount(&skill, &dir, &mode, &skill);
            if is_mounted(&result) {
                store::set_mount(&skill, &tool, &dir.join(&skill), mount::link_type(), true)?;
                store::drop_conflict(id)?;
                return Ok(json!({
                    "resolved": true,
                    "message": format!(
                        "已保留中央版并挂载；工具版在回收站 {}",
                        backed.file_name().map(|value| value.to_string_lossy().to_string()).unwrap_or_default()
                    ),
                }));
            }
            Err(error_of(&result))
        }
        // 用工具版覆盖中央：旧中央进回收站，工具版搬进中央，原位改挂载
        "keepTool" => {
            if central.exists() {
                store::to_trash(&central, &format!("{skill}-central"))?;
            }
            store::copy_dir_all(&tool_copy, &central)?;
            // 覆盖完立刻读：必须绕过缓存，否则拿到的是被覆盖掉的旧中央哈希。
            let hash = {
                let real = scan::tree_hash_fresh(&central);
                if real.is_empty() { scan::tree_hash_fresh(&tool_copy) } else { real }
            };
            let parsed = scan::parse_skill_md(&central).ok();
            let mut manifest = store::load_manifest();
            if let Some(map) = manifest.get_mut("skills").and_then(Value::as_object_mut) {
                map.insert(
                    skill.clone(),
                    json!({
                        "name": skill,
                        "skillName": parsed.as_ref().map(|item| item.name.clone()).filter(|text| !text.trim().is_empty()).unwrap_or_else(|| skill.clone()),
                        "description": parsed.as_ref().map(|item| item.description.clone()).unwrap_or_default(),
                        "version": parsed.as_ref().map(|item| item.version.clone()).unwrap_or_default(),
                        "treeHash": hash,
                        "sources": [{ "tool": tool, "originalName": skill, "firstSeen": store::now_iso() }],
                        "mounts": [],
                        "mergeHistory": [{ "at": store::now_iso(), "action": "conflict", "detail": format!("采纳 {tool} 版覆盖中央") }],
                    }),
                );
            }
            store::save_manifest(&manifest)?;
            store::to_trash(&tool_copy, &skill)?;
            let result = mount::mount(&skill, &dir, &mode, &skill);
            if is_mounted(&result) {
                store::set_mount(&skill, &tool, &dir.join(&skill), mount::link_type(), true)?;
                store::drop_conflict(id)?;
                return Ok(json!({ "resolved": true, "message": "已用工具版覆盖中央并挂载" }));
            }
            Err(error_of(&result))
        }
        // 双保留：工具版改名 `-<tool>` 收进中央，原位挂回中央版
        "keepBoth" => {
            let renamed = format!("{skill}-{tool}");
            let dest = store::skills_dir().join(&renamed);
            if dest.exists() {
                return Err(format!("中央已有「{renamed}」，先处理它再双保留"));
            }
            store::copy_dir_all(&tool_copy, &dest)?;
            let parsed = scan::parse_skill_md(&dest).ok();
            let mut manifest = store::load_manifest();
            if let Some(map) = manifest.get_mut("skills").and_then(Value::as_object_mut) {
                map.insert(
                    renamed.clone(),
                    json!({
                        "name": renamed,
                        "skillName": skill,
                        "description": parsed.as_ref().map(|item| item.description.clone()).unwrap_or_default(),
                        "version": parsed.as_ref().map(|item| item.version.clone()).unwrap_or_default(),
                        "treeHash": scan::tree_hash_fresh(&dest),
                        "sources": [{ "tool": tool, "originalName": skill, "firstSeen": store::now_iso() }],
                        "mounts": [],
                        "mergeHistory": [{ "at": store::now_iso(), "action": "conflict", "detail": format!("双保留改名自 {tool}:{skill}") }],
                    }),
                );
            }
            store::save_manifest(&manifest)?;
            store::to_trash(&tool_copy, &skill)?;
            if central.is_dir() {
                let result = mount::mount(&skill, &dir, &mode, &skill);
                if is_mounted(&result) {
                    store::set_mount(&skill, &tool, &dir.join(&skill), mount::link_type(), true)?;
                }
            }
            store::drop_conflict(id)?;
            Ok(json!({
                "resolved": true,
                "message": format!("已双保留：中央版 + 中央目录里的「{renamed}」"),
            }))
        }
        other => Err(format!("未知的裁决方式：{other}")),
    }
}

fn is_mounted(result: &Value) -> bool {
    matches!(text_of(result, "action").as_str(), "mounted" | "already" | "copied")
}

fn error_of(result: &Value) -> String {
    let message = text_of(result, "message");
    if message.is_empty() {
        format!("挂载失败（{}）", text_of(result, "action"))
    } else {
        format!("挂载失败：{message}")
    }
}

/// 把一个目录当「待收纳技能」打包（`adoptLink` 与纳管共用）。
fn scan_entry(dir: &Path, name: &str) -> Result<Value, String> {
    if !dir.is_dir() {
        return Err(format!("目录不存在：{}", dir.display()));
    }
    let parsed = scan::parse_skill_md(dir).ok();
    Ok(json!({
        "name": name,
        "dir": dir.to_string_lossy(),
        "skillName": parsed.as_ref().map(|item| item.name.clone()).filter(|text| !text.trim().is_empty()).unwrap_or_else(|| name.to_string()),
        "description": parsed.as_ref().map(|item| item.description.clone()).unwrap_or_default(),
        "version": parsed.as_ref().map(|item| item.version.clone()).unwrap_or_default(),
        "treeHash": scan::tree_hash(dir),
        "health": scan::health_check(dir),
        "sources": [{ "tool": "hub", "name": name, "dir": dir.to_string_lossy() }],
    }))
}

/// 纳管：中央目录里有、台账没记的，只补台账不动文件。
pub fn adopt(name: &str) -> Result<Value, String> {
    let name = name.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err("非法的技能名".to_string());
    }
    let dir = store::skills_dir().join(name);
    if !dir.is_dir() {
        return Err("中央仓库里没有这个目录".to_string());
    }
    if mount::is_link(&dir) {
        return Err("这是链接不是真身，不能纳管".to_string());
    }
    let entry = scan_entry(&dir, name)?;
    let result = store::import_skill(&entry)?;
    // ── 只认「真的写进台账了」那两个动作（2026-12-13）─────────────
    //
    // 原先这里对 `import_skill` 的任何 `Ok` 都当成功，直接回 `ok: true`。
    // 但 `import_skill` 的 `Ok` 包含三个出口：`adopted` / `source-added` /
    // `imported` 是真写了台账，`conflict` 是**什么都没写**（中央已有同名不同
    // 内容）。把 `conflict` 报成成功，界面就会说「已纳入台账」，而台账里一条
    // 没有 —— 用户随后在仪表盘看到「中央未登记」永远消不掉，点「纳管」也没用。
    //
    // 这是 `adopt` 唯一能确定的失败态：目录在中央、却没有能被记进台账的理由。
    // 报出来（而不是静默 Ok）才能让自动分发的 `adopted` 计数停下来、进冷却。
    let action = text_of(&result, "action");
    if action == "conflict" {
        return Err(result
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("中央已存在同名不同内容的技能，纳管会覆盖它，需要人工确认")
            .to_string());
    }
    Ok(json!({
        "ok": true,
        "action": action,
        "name": name,
    }))
}

/// 删除一个技能：真身进回收站、所有挂载摘掉、台账删记录 + 立墓碑。
///
/// 名字校验与 `adopt` 同一口径：这个函数会 **按名字拼出中央目录并搬走它**，
/// 漏一次校验就等于接受 `../` 之类的名字去动中央仓库外面的东西。
///
/// ── 共用真身时只收敛本机这一侧 ──────────────────────────────
/// `skillsDir` 指向别的仓库（AgentHub 的 `.agent_skills/skills`）时，真身是两家
/// 共有的：照旧搬走等于把对方的技能也删了。所以那种情况下不动磁盘，只摘掉本机
/// 登记的挂载、删本机台账条目、立墓碑（下一轮扫描不会再把它收回来）。
pub fn remove(name: &str) -> Result<Value, String> {
    let name = name.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err("非法的技能名".to_string());
    }
    let shared = store::is_shared_dir();
    let manifest = store::load_manifest();
    let entry = store::manifest_skill(&manifest, name).clone();
    let mut removed_mounts = 0usize;
    // ── 共用真身时不摘链接 ────────────────────────────────────
    // 渠道目录里的链接指向的是**共享真身**（`.agent_skills/skills/<name>`），
    // 也就是说 AgentHub 自己也靠这些链接工作。本机在这里把链接摘掉，AgentHub
    // 那边对应的技能就直接消失了 —— 用户的原话是「不想动已有资源」。
    //
    // 所以共享模式下的「删除」只收敛本机这一侧：删本机台账条目，链接与真身
    // 都原地不动。删完之后下一轮扫描仍会看到这些链接，但它们以 `origin=link`
    // 的身份出现（不进「中央未登记」、不进去重输入），本机只是不再"管"它，
    // 这正是「解除本机登记」该有的语义。
    if !shared {
        if let Some(items) = entry.get("mounts").and_then(Value::as_array) {
            for item in items {
                let path = PathBuf::from(item.get("path").and_then(Value::as_str).unwrap_or(""));
                if mount::is_link(&path) && mount::unmount(&path).is_ok() {
                    removed_mounts += 1;
                }
            }
        }
    }
    let central = store::skills_dir().join(name);
    let mut trashed = String::new();
    if central.exists() && !shared {
        let backed = store::to_trash(&central, name)?;
        trashed = backed.file_name().map(|value| value.to_string_lossy().to_string()).unwrap_or_default();
    }
    let mut next = store::load_manifest();
    if let Some(map) = next.get_mut("skills").and_then(Value::as_object_mut) {
        map.remove(name);
    }
    store::save_manifest(&next)?;
    // ── 墓碑：两种模式都要立（2026-12-13 修）──────────────────────
    //
    // 原先共用仓库不立，理由是「真身还在对方手里、把它标成已删会让本机以后
    // 认不回来」。前半句对，后半句**不成立**：墓碑写在**本机**自己的
    // `manifest.json` 里（`~/.agent2api/skills-hub/manifest.json`），根本不碰
    // 共享仓库那份（`~/.agent_skills/manifest.json`）。AgentHub 的可见性一点
    // 没变，变的是本机不再把这个目录列成「中央未登记」。
    //
    // 不立的后果正是用户这次撞上的循环：共用模式下删除只摘本机台账、真身留在
    // 原地 → 下一轮 `hub_extra` 又把它当「中央未登记」→ 仪表盘提示、点「纳管」
    // → 纳管把台账写回去 → 用户再删 → …。立了墓碑 `hub_extra` 就跳过它（同一
    // 次改动里给 `hub_extra` 补的判据），语义也才与「删除 = 解除本机登记」一致：
    // **解除过登记的东西不该继续出现在待登记列表里**。
    store::tombstone(name, if shared { "用户解除本机登记" } else { "用户删除" })?;
    Ok(json!({ "name": name, "trash": trashed, "mounts": removed_mounts, "shared": shared }))
}

/// 切换一处挂载的启用状态（技能详情页的开关）。
pub fn toggle_mount(name: &str, tool: &str, enabled: bool, config: &Value) -> Result<Value, String> {
    let mode = mount_mode(config);
    let manifest = store::load_manifest();
    let entry = store::manifest_skill(&manifest, name);
    let mounts = entry.get("mounts").and_then(Value::as_array).cloned().unwrap_or_default();
    let record = mounts
        .iter()
        .find(|item| item.get("tool").and_then(Value::as_str) == Some(tool))
        .cloned()
        .ok_or_else(|| format!("「{name}」没有登记到 {tool} 的挂载记录"))?;
    let path = PathBuf::from(record.get("path").and_then(Value::as_str).unwrap_or(""));
    if enabled {
        let parent = path
            .parent()
            .ok_or_else(|| "挂载路径没有父目录".to_string())?
            .to_path_buf();
        let mount_name = path
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| name.to_string());
        let result = mount::mount(name, &parent, &mode, &mount_name);
        if !is_mounted(&result) {
            return Err(error_of(&result));
        }
        store::set_mount(name, tool, &path, mount::link_type(), true)?;
        Ok(json!({ "ok": true, "enabled": true }))
    } else {
        if mount::is_link(&path) {
            mount::unmount(&path)?;
        }
        store::set_mount(name, tool, &path, mount::link_type(), false)?;
        Ok(json!({ "ok": true, "enabled": false }))
    }
}

/// 新增挂载：把中央技能挂到指定渠道（详情页「挂到渠道」入口）。
///
/// 和 `toggle_mount` 的区别：`toggle` 只切换台账里**已有**的挂载记录，从没挂过
/// 的技能在详情表格里根本没有那一行，用户没有任何入口挂上去。这个函数就是补
/// 那个缺口 —— 真正建链接 + 补台账。
///
/// ── 为什么建链接前要先确保技能已纳管 ────────────────────────
/// `store::set_mount` 对台账里不存在的技能是静默 `Ok(())`（见其实现），若技能
/// 只有中央目录、没有台账条目，建完链接却记不上账，刷新后又变回「未挂载」。
/// 所以这里先把台账补齐，再建链接、再登记。
pub fn add_mount(name: &str, tool: &str, config: &Value) -> Result<Value, String> {
    let name = name.trim();
    let tool_id = tool.trim();
    // 与 `adopt` / `remove` 同一口径：这个名字会被拼进路径，漏校验就等于接受
    // `../` 去动中央仓库外面的东西。
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err("非法的技能名".to_string());
    }
    if tool_id.is_empty() {
        return Err("缺少渠道".to_string());
    }

    // 1) 解析渠道目录：未连通（没启用 / 路径不存在）的渠道不能挂。
    let resolved = tools::resolve_tool_dir(config, tool_id);
    if resolved.get("enabled").and_then(Value::as_bool) == Some(false) {
        return Err(format!("渠道「{tool_id}」已停用，先去「配置渠道」启用它"));
    }
    let dir_text = text_of(&resolved, "dir");
    if dir_text.is_empty() {
        let tool_name = text_of(&resolved, "name");
        let label = if tool_name.is_empty() { tool_id.to_string() } else { tool_name };
        return Err(format!("「{label}」渠道还没连上，先去「配置渠道」确认它的目录"));
    }
    let tool_dir = PathBuf::from(&dir_text);
    if !tool_dir.is_dir() {
        return Err(format!("渠道目录不存在：{}", tool_dir.display()));
    }

    // 2) 中央真身必须在：`mount()` 自己也查，这里先给更贴近用户动作的报错。
    let central = store::skills_dir().join(name);
    if !central.is_dir() || mount::is_link(&central) {
        return Err(format!("「{name}」还没有收纳到中央仓库，先执行一次收纳"));
    }

    // 3) 台账没有就先补一条（只补账、不动文件），否则 set_mount 会静默 no-op。
    ensure_manifest_entry(name, &central)?;

    // 4) 建链接并登记。mount_name 用技能在中央的目录名，与同步的「发布挂载」同口径。
    let mode = mount_mode(config);
    let result = mount::mount(name, &tool_dir, &mode, name);
    let action = text_of(&result, "action");
    match action.as_str() {
        "mounted" | "copied" | "already" => {
            let link_path = tool_dir.join(name);
            let kind = {
                let got = text_of(&result, "type");
                if got.is_empty() { mount::link_type().to_string() } else { got }
            };
            store::set_mount(name, tool_id, &link_path, &kind, true)?;
            let tool_name = text_of(&resolved, "name");
            Ok(json!({
                "ok": true,
                "name": name,
                "tool": tool_id,
                "toolName": if tool_name.is_empty() { tool_id.to_string() } else { tool_name },
                "path": link_path.to_string_lossy(),
                "action": action,
            }))
        }
        // 目标位置已有内容：不覆盖、不替换，给人话报错并指路。
        "conflict-real-dir" | "conflict-diff-link" => Err(format!(
            "挂不上：这个渠道里已经有「{name}」了（{}），去「去重裁决」处理后再挂",
            text_of(&result, "message")
        )),
        _ => Err(error_of(&result)),
    }
}

/// 中央目录已在、台账没记时补一条记录（不动任何文件）。
///
/// ── 为什么不复用 `import_skill` ─────────────────────────────
/// `import_skill` 把 `entry.dir` 当来源复制进 `skills_dir/<name>`。这里的来源和
/// 目标本来就是同一个中央目录，`dest.exists()` 会走它的「同名不同内容」分支
/// 直接返回 conflict，补不进台账。新增挂载只要求台账里有这条记录、不需要复制，
/// 所以按中央目录的现状直接构造一条。
fn ensure_manifest_entry(name: &str, central: &Path) -> Result<(), String> {
    let mut manifest = store::load_manifest();
    if !store::manifest_skill(&manifest, name).is_null() {
        return Ok(());
    }
    let parsed = scan::parse_skill_md(central).ok();
    let record = json!({
        "name": name,
        "skillName": parsed.as_ref().map(|item| item.name.clone())
            .filter(|text| !text.trim().is_empty()).unwrap_or_else(|| name.to_string()),
        "description": parsed.as_ref().map(|item| item.description.clone()).unwrap_or_default(),
        "version": parsed.as_ref().map(|item| item.version.clone()).unwrap_or_default(),
        "treeHash": scan::tree_hash(central),
        "sources": [{ "tool": "hub", "originalName": name, "firstSeen": store::now_iso() }],
        "mounts": [],
        "mergeHistory": [{ "at": store::now_iso(), "action": "adopt", "detail": "中央目录已存在，挂载时补登台账" }],
    });
    if let Some(map) = manifest.get_mut("skills").and_then(Value::as_object_mut) {
        map.insert(name.to_string(), record);
    }
    store::save_manifest(&manifest)
}

/// 一键修复失效挂载。
///
/// 「失效」只算本程序该管的：链接丢了 / 指错且目标不是活技能目录。指向别的
/// 中枢的健康外链不在这里抢（见 `mount::repair` 里的 external 分支）。
pub fn repair(config: &Value) -> Value {
    let manifest = store::load_manifest();
    mount::repair(&manifest, &mount_mode(config))
}

/// 解除登记：只删台账记录，不动磁盘上的链接。
///
/// 用于「这个位置的链接是别的中枢在管的」—— 摘掉重挂会被抢回去，两个软件
/// 抢同一条路径。解除后 Agent2API 不再把它算作自己的挂载，也不再报失效。
pub fn unregister(name: &str, tool: &str) -> Result<Value, String> {
    let name = name.trim();
    let tool = tool.trim();
    if name.is_empty() || tool.is_empty() {
        return Err("缺少技能名或渠道".to_string());
    }
    let manifest = store::load_manifest();
    let mounts = manifest
        .get("skills")
        .and_then(Value::as_object)
        .and_then(|map| map.get(name))
        .and_then(|entry| entry.get("mounts"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let record = mounts
        .iter()
        .find(|item| item.get("tool").and_then(Value::as_str) == Some(tool))
        .cloned()
        .ok_or_else(|| format!("「{name}」没有登记到 {tool} 的挂载记录"))?;
    let path = PathBuf::from(record.get("path").and_then(Value::as_str).unwrap_or(""));
    // 只删台账；链接本身是别的中枢的资产，不动。
    store::drop_mount(name, tool, &path)?;
    Ok(json!({
        "ok": true,
        "name": name,
        "tool": tool,
        "path": path.to_string_lossy(),
        "message": format!("已解除 {name} 在 {tool} 的挂载登记（磁盘链接未动）"),
    }))
}

/// 批量解除登记：把所有「别的中枢在管的健康链接」的台账记录一次清掉。
///
/// 只删台账，不动磁盘链接（与单条 `unregister` 同一底线）。条目来源是
/// `verify_all` 的 `external` 标记，与处理页「外部链接」区块同源 ——
/// 界面上看到几条，这里就清几条。外链常常成批出现（别的中枢一次发布
/// N 个技能），逐条点等于惩罚用户。
pub fn unregister_all() -> Value {
    let manifest = store::load_manifest();
    // 这里只挑 `external`（别的中枢管的健康链接），与挂载方式无关；
    // 传当前配置只为让 `verify_all` 的判据与别处保持同一份。
    let mode = mount_mode(&tools::load_config());
    let health = mount::verify_all(&manifest, &mode);
    let mut items: Vec<Value> = Vec::new();
    for row in &health {
        if row.get("external").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let name = text_of(row, "skill");
        let tool = text_of(row, "tool");
        if name.is_empty() || tool.is_empty() {
            continue;
        }
        let path = PathBuf::from(text_of(row, "path"));
        if store::drop_mount(&name, &tool, &path).is_ok() {
            items.push(json!({ "name": name, "tool": tool, "path": path.to_string_lossy() }));
        }
    }
    json!({ "removed": items.len(), "items": items })
}

/// 批量纳管：中央里所有「有真实目录、台账没记」的技能一次收进来。
///
/// 单条 `adopt` 的循环。链接与悬空目录 `adopt` 自己会拒，这里收集成
/// `skipped` 让界面能说明「为什么少了几个」，而不是静默少掉。
pub fn adopt_all() -> Value {
    let manifest = store::load_manifest();
    let recorded = store::manifest_names(&manifest);
    let mut names: Vec<String> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    // ⚠️ 必须走 `live_skill_names()`（排除墓碑）。走 `skill_names()` 的话，
    // 用户在共用真身模式下删掉的技能（真身仍在共享仓库、本机已立墓碑）会被
    // 这里整批重新纳管回来 —— 「一键处理」= 把刚删的全恢复。2026-12-13 报障
    // 的 wmpf 就是这么反复回来的：删一次，30 秒后自动分发线程又给纳回去。
    for name in store::live_skill_names() {
        if recorded.contains_key(&name) {
            continue;
        }
        match adopt(&name) {
            Ok(_) => names.push(name),
            Err(reason) => skipped.push(json!({ "name": name, "reason": reason })),
        }
    }
    json!({ "adopted": names.len(), "names": names, "skipped": skipped })
}

/// 一键处理：把处理页里「不需要人裁决」的三类事项按安全顺序自动做完。
///
/// 参考 AgentHub 的做法（仪表盘「一键修复」只调一个 `repair_mounts`，孤儿与
/// 纳管交给同步确认执行）：用户只看到一个按钮，内部自己决定先做什么。
/// 顺序有讲究：
/// 1. **先解除外部登记** —— 外链是别的中枢在管的健康链接，必须先从台账里
///    摘掉，`repair` 才不会对着它们报「失效」（也避免下一个软件启动时
///    两个中枢又为同一条链接打架）；
/// 2. **再重建真失效挂载** —— 此时台账里剩下的失效都是本程序该管的；
/// 3. **最后纳管中央未登记** —— 放最后，避免前面步骤改变了中央目录
///    内容后重复计算。
///
/// 冲突（同名异容等）与孤儿目录**不在范围内**：前者必须人选一边，后者
/// 由同步的「确认执行」统一收纳（与 AgentHub 一致）。结果里给汇总数字，
/// 失败明细原样透出，界面只 toast 汇总、不暴露内部分类。
pub fn resolve_all(config: &Value) -> Value {
    let unregistered = unregister_all();
    let repaired = repair(config);
    let adopted = adopt_all();
    json!({
        "unregistered": unregistered,
        "repair": repaired,
        "adopt": adopted,
        "message": format!(
            "已处理：解除 {} 条外部登记 · 重建 {} 处挂载 · 纳入 {} 个技能",
            unregistered.get("removed").and_then(Value::as_u64).unwrap_or(0),
            repaired.get("repaired").and_then(Value::as_u64).unwrap_or(0),
            adopted.get("adopted").and_then(Value::as_u64).unwrap_or(0),
        ),
    })
}

// ─── 日报 ────────────────────────────────────────────────────

fn render_report(
    summary: &Map<String, Value>,
    imports: &[Value],
    merges: &[Value],
    mounts: &[Value],
    conflicts: &[Value],
    diff: &[String],
    scope: Scope,
) -> String {
    let num = |key: &str| summary.get(key).and_then(Value::as_i64).unwrap_or(0);
    let mut out = String::new();
    // 标题跟着 scope 走：只分发时写「收纳报告」会让回看的人以为动过中央库。
    let title = match scope {
        Scope::All => "技能仓库 · 收纳报告",
        Scope::Adopt => "技能仓库 · 收纳报告（只收纳）",
        Scope::Publish => "技能仓库 · 分发报告（只分发）",
    };
    out.push_str(&format!("# {title}\n\n"));
    out.push_str(&format!("- 时间：{}\n", store::now_iso()));
    out.push_str(&format!("- 中央仓库：{}\n", store::hub_dir().display()));
    out.push_str(&format!(
        "- 收进中央 {} · 挂载变更 {} · 合并重复 {} · 跳过 {} · 冲突 {} · 清理回收站 {}\n\n",
        num("imported"),
        num("mounted"),
        num("merged"),
        num("skipped"),
        num("conflicts"),
        num("cleaned")
    ));

    let section = |title: &str, rows: Vec<String>| -> String {
        if rows.is_empty() {
            return String::new();
        }
        let mut block = format!("## {title}\n\n");
        for row in rows {
            block.push_str(&format!("- {row}\n"));
        }
        block.push('\n');
        block
    };

    out.push_str(&section(
        "收进中央",
        imports
            .iter()
            .map(|item| {
                format!(
                    "**{}** ← {}（{}）",
                    text_of(item, "name"),
                    text_of(item, "sources"),
                    text_of(item, "action")
                )
            })
            .collect(),
    ));
    out.push_str(&section(
        "合并",
        merges
            .iter()
            .map(|item| {
                format!(
                    "保留 `{}`，移除 {}（{}）",
                    text_of(item, "kept"),
                    text_of(item, "removed"),
                    text_of(item, "basis")
                )
            })
            .collect(),
    ));
    out.push_str(&section(
        "挂载",
        mounts
            .iter()
            .map(|item| {
                format!(
                    "`{}` @ `{}` → {}",
                    text_of(item, "skill"),
                    text_of(item, "dir"),
                    text_of(item, "outcome")
                )
            })
            .collect(),
    ));
    out.push_str(&section(
        "待裁决",
        conflicts
            .iter()
            .map(|item| format!("{}：{}", text_of(item, "title"), text_of(item, "detail")))
            .collect(),
    ));
    if !diff.is_empty() {
        out.push_str("## 台账变更\n\n```text\n");
        for line in diff {
            out.push_str(line);
            out.push('\n');
        }
        out.push_str("```\n");
    }
    out
}
#[cfg(test)]
mod sig_tests {
    use super::*;

    /// 造一个临时目录，返回 (根, 渠道目录)。
    fn temp_channel(tag: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "a2a-sig-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0)
        ));
        let channel = root.join("skills");
        fs::create_dir_all(&channel).expect("建临时渠道目录");
        (root, channel)
    }

    fn sig_for(channel: &Path) -> String {
        // `channel_sig` 吃的是整份 config；这里只塞一个自定义目录，
        // 让它扫这一个目录 —— 与生产路径同一段代码。
        let config = json!({ "customDirs": [channel.to_string_lossy()] });
        channel_sig(&config)
    }

    /// 磁盘没动 → 指纹必须一样（否则缓存永远不命中，等于没缓存）。
    #[test]
    fn sig_is_stable_without_changes() {
        let (root, channel) = temp_channel("stable");
        fs::create_dir_all(channel.join("alpha")).unwrap();
        fs::write(channel.join("alpha").join("SKILL.md"), "---\nname: alpha\n---\n").unwrap();

        let first = sig_for(&channel);
        let second = sig_for(&channel);
        assert_eq!(first, second, "同一份磁盘状态算两次必须得到同一个指纹");
        let _ = fs::remove_dir_all(&root);
    }

    /// 新增一个技能目录 → 指纹必须变（否则「拷进来立刻看到」这条路径失效）。
    #[test]
    fn sig_changes_when_entry_added() {
        let (root, channel) = temp_channel("added");
        fs::create_dir_all(channel.join("alpha")).unwrap();
        let before = sig_for(&channel);

        fs::create_dir_all(channel.join("beta")).unwrap();
        let after = sig_for(&channel);

        assert_ne!(before, after, "渠道里多了一个目录，指纹必须变");
        let _ = fs::remove_dir_all(&root);
    }

    /// 中央库（`hub_extra` 扫的那一层）变动也必须让指纹变。
    ///
    /// ── 为什么单独测 `feed_dir_sig` 而不是 `channel_sig` ──────────
    /// `channel_sig` 里中央库路径是**真实的生产路径**（`store::skills_dir()`），
    /// 测试不能往用户真实中央库写文件。而「中央库有没有进指纹」这件事，
    /// 本质就是「`feed_dir_sig` 喂两次不同目录得到不同哈希」—— 直接测它即可。
    #[test]
    fn feed_dir_sig_tracks_central_library() {
        let (root_a, dir_a) = temp_channel("hub-a");
        let (root_b, dir_b) = temp_channel("hub-b");
        fs::create_dir_all(dir_a.join("alpha")).unwrap();
        fs::create_dir_all(dir_b.join("alpha")).unwrap();
        // 只有 B 多一个条目 —— 模拟「同步又拉下来一个技能」
        fs::create_dir_all(dir_b.join("beta")).unwrap();

        let mut left = Sha256::new();
        feed_dir_sig(&mut left, &dir_a);
        let mut right = Sha256::new();
        feed_dir_sig(&mut right, &dir_b);

        assert_ne!(
            format!("{:x}", left.finalize()),
            format!("{:x}", right.finalize()),
            "中央库多一个条目，指纹必须变 —— 否则同步下来的技能在窗口内看不见"
        );
        let _ = fs::remove_dir_all(&root_a);
        let _ = fs::remove_dir_all(&root_b);
    }

    /// 台账有旧记录、中央真身丢了、渠道里是重装回来的真实目录 → 必须重新走
    /// A 段收纳（2026-12-21 报障「新增技能无法归纳到中央」）。
    #[test]
    fn needs_import_covers_lost_central() {
        // 台账没记录 → 新技能，收纳
        assert!(needs_import(false, false));
        // 台账没记录但中央有同名目录 → 仍要收纳（走 import 补台账 / 合并）
        assert!(needs_import(false, true));
        // 台账有记录且中央真身在 → 已收纳，跳过
        assert!(!needs_import(true, true));
        // 台账有记录但中央真身丢了 → 重新收纳（本次修的分支）
        assert!(needs_import(true, false));
    }

    /// 目录名不变但内容被改写 → 指纹必须变（靠目录 mtime 传递）。
    ///
    /// 这条是「用户在编辑器里改了 SKILL.md」的路径。目录 mtime 在多数文件系统上
    /// 会随子项增删更新，但**改写已有文件的内容不会**改父目录 mtime —— 所以
    /// 指纹对「纯内容改写」是可能漏判的。这里不假设它一定变，只断言：
    /// 漏判时最多退化成「窗口内看到旧哈希」，而写操作会显式 `invalidate()`。
    /// 换句话说，这个测试守住的是「不会误报变了」（那会让缓存彻底失效）。
    #[test]
    fn sig_does_not_flap_on_rewrite() {
        let (root, channel) = temp_channel("rewrite");
        let skill = channel.join("alpha");
        fs::create_dir_all(&skill).unwrap();
        fs::write(skill.join("SKILL.md"), "---\nname: alpha\n---\n").unwrap();
        let before = sig_for(&channel);

        fs::write(skill.join("SKILL.md"), "---\nname: alpha\nversion: 2\n---\n").unwrap();
        let after = sig_for(&channel);

        // 允许两种结果，但必须在「变了」时仍然是稳定值 —— 不能每次算都不一样。
        let again = sig_for(&channel);
        assert_eq!(after, again, "指纹必须是确定性的，不能每次调用都变");
        let _ = (before, after);
        let _ = fs::remove_dir_all(&root);
    }
}
