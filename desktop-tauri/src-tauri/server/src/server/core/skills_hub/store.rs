//! 技能仓库 · 台账与回收站（manifest / 冲突队列 / 日报 / .trash）。
//!
//! ── 中央仓库的目录布局 ──────────────────────────────────────
//! ```text
//! <hub>/
//!   manifest.json     台账：每个技能一份真身记录（来源 / 挂载 / 变更历史）
//!   conflicts.json    待裁决队列（同名异容、链接指向异常、跨设备残留）
//!   skills/<name>/    真身目录 —— 全机唯一一份，其余位置都是指向它的链接
//!   .trash/<name>.<ts> 回收站（删技能 / 原位转挂载前的旧目录）
//!   reports/sync-<ts>.md 每次同步的 Markdown 报告
//! ```
//!
//! ── 为什么真身放在这里而不是各客户端目录里 ──────────────────
//! 四个客户端各有一份同名技能，改一处另外三处就旧了 —— 于是「你改的是哪个」
//! 变成每天都要回答的问题。收成一份真身、其余位置改链接之后，改任意一处就是
//! 改全部。这条也正是「份消除」这个指标的含义。
//!
//! ── 为什么 manifest 里要有 deleted 墓碑 ─────────────────────
//! 删掉的技能会在下一次扫描里「重新出现」—— 因为别的工具目录里还留着副本。
//! 墓碑记住「这个技能是用户主动删的」，扫描时跳过它，否则删除成了永远删不掉。
//!
//! ── 写盘为什么一律 tmp + rename ─────────────────────────────
//! 台账写一半断电留下半个 JSON，整个仓库就「没了」（解析失败 → 当成空台账 →
//! 下一次同步把所有链接判成野链接）。tempfile 名带 pid：两个进程共享同一个
//! 仓库时（桌面端 + 命令行），固定名字会让彼此把对方的半成品改名走。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use super::scan;
use super::tools;

/// 台账版本号。改了结构（不是新增可选字段）才 +1，供将来迁移判断。
const MANIFEST_VERSION: i64 = 1;

/// 自动采用仓库的探测缓存（进程级快照，见 `adoptable_repo`）。
static ADOPT_CACHE: Mutex<Option<(Instant, Option<PathBuf>)>> = Mutex::new(None);
const ADOPT_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// 清掉自动采用的探测缓存（改了配置 / 新建了仓库后要立刻重算）。
pub fn clear_adopt_cache() {
    let mut cache = ADOPT_CACHE.lock().unwrap_or_else(|error| error.into_inner());
    *cache = None;
}

/// 中央仓库根目录。默认落在网关数据目录下，可被配置的 `hubDir` 改走
/// （换盘 / 放进同步盘的人不少）。
pub fn hub_dir() -> PathBuf {
    let config = tools::load_config();
    let custom = config.get("hubDir").and_then(Value::as_str).unwrap_or("").trim();
    if custom.is_empty() {
        crate::server::config::config_dir().join("skills-hub")
    } else {
        tools::expand_path(custom)
    }
}

/// 真身目录。默认 `<hub>/skills`，可被配置的 `skillsDir` 指到**现成的外部仓库**
/// （典型：AgentHub 的 `~/.agent_skills/skills`），做到「共用一份真身、不复制」。
///
/// 共用是可写的：本机收纳新技能、从渠道导入技能都写进这个目录，和 AgentHub
/// 看到的是同一批文件。会各管各的只有台账 —— 本机从不回写对方的 manifest。
///
/// 两种填法都接受：填到 skills 那一层（`…\.agent_skills\skills`）直接用；填到仓库
/// 那一层（`…\.agent_skills`）自动补一层 `skills`。判据是「下面有没有 skills 子目录」，
/// 这样用户复制粘贴哪个路径都不会挂到空目录上。
///
/// ── 没配的时候为什么不是「空仓库」 ──────────────────────────
/// 用户从 AgentHub 迁过来时，本机已经有一份 108 个技能、带台账的现成仓库。
/// 若默认从空的 `<hub>/skills` 起步，他看到的会是「108 个未登记 + 全部未挂载」，
/// 然后被要求去配置页手填一个路径 —— 这条路实测走不通（配置页那个输入框在折叠
/// 档位里，用户找不到，`skillsHubConfig` 一次都没落库）。
/// 所以未配置时先探一遍本机现成仓库，有就直接采用：开箱即「已挂载」，
/// 不复制、不搬家、不动 AgentHub。用户想换回来，配置页填 `hubDir` 或显式
/// 设 `skillsDir` 即可。
pub fn skills_dir() -> PathBuf {
    let config = tools::load_config();
    let custom = config.get("skillsDir").and_then(Value::as_str).unwrap_or("").trim();
    if custom.is_empty() {
        if let Some(repo) = adoptable_repo() {
            return repo;
        }
        return hub_dir().join("skills");
    }
    let path = tools::expand_path(custom);
    if path.join("skills").is_dir()
        && !path
            .file_name()
            .map(|name| name.to_string_lossy().eq_ignore_ascii_case("skills"))
            .unwrap_or(false)
    {
        path.join("skills")
    } else {
        path
    }
}

/// 仓库根：技能真身目录的上一层（仪表盘页头芯片显示那个路径）。
///
/// ── 为什么不是 `hub_dir()` ──────────────────────────────────
/// 共用 AgentHub 真身时，`hub_dir()` 是 Agent2API 自己的台账盒
/// （`manifest.json` / `.trash` / `reports`），里面**没有技能**；拿它当「仓库」
/// 会指到一个空目录。而 `skills_dir()` 的父目录正是真身仓库的根 ——
/// 共用时就是 `~/.agent_skills`，与 AgentHub 芯片显示的路径完全一致；
/// 非共用时就是 `hub_dir()`（`skills/` 是它的子目录），两种形态都对得上。
pub fn repo_root() -> PathBuf {
    skills_dir()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(hub_dir)
}

pub fn trash_dir() -> PathBuf {
    hub_dir().join(".trash")
}/// 未配置 `skillsDir` 时，本机有没有一份「值得直接采用」的现成仓库。
///
/// ── 采用条件（缺一不可，宁可不采用也不能抢数据）──────────────
/// 1. 候选仓库有 `manifest.json`（被某个中枢真正管着，不是空壳）；
/// 2. 候选仓库的 `skills/` 里有真实技能目录（不算链接）；
/// 3. **本机默认仓库里的技能，候选仓库里都有**。
///
/// 第 3 条是最关键的一条，也是「本机为空才采用」这个粗糙判据的反面：
/// 本机默认库往往不是空的 —— 用户先用过一阵子，库里有几个自己收进来的技能。
/// 但那些技能很可能**本来就在候选仓库里**（渠道里的链接全指向 `.agent_skills`，
/// 收纳时真身落在那儿，本机只是多留了一份）。这种情况下不采用，等于把 108 个
/// 已挂载的技能全判成「未登记」；而采用它一个都不会丢 —— 两边是同一批文件。
///
/// 反过来，只要本机库里有**候选仓库没有的**技能，就不采用：那才是用户真正
/// 独有的数据，换库等于让它凭空消失。
fn adoptable_repo() -> Option<PathBuf> {
    // `skills_dir()` 是所有页面每次刷新都要调的热路径，探测要 readdir 好几个仓库，
    // 不能每次重算。用进程级快照 + 30 秒 TTL：目录刚建出来时最多晚半分钟被看见，
    // 但不会让一次页面刷新扫几十个目录。写配置（save_config）会显式清掉它。
    {
        let cache = ADOPT_CACHE.lock().unwrap_or_else(|error| error.into_inner());
        if let Some((stamp, value)) = cache.as_ref() {
            if stamp.elapsed() < ADOPT_TTL {
                return value.clone();
            }
        }
    }
    let found = probe_adoptable_repo();
    let mut cache = ADOPT_CACHE.lock().unwrap_or_else(|error| error.into_inner());
    *cache = Some((Instant::now(), found.clone()));
    found
}

/// 探测本身（无缓存）。
fn probe_adoptable_repo() -> Option<PathBuf> {
    let own = hub_dir().join("skills");
    let own_names = real_skill_names(&own);

    let mut best: Option<(usize, PathBuf)> = None;
    for row in tools::shared_repo_candidates() {
        let skills = row.get("skillsDir").and_then(Value::as_str).unwrap_or("");
        let count = row.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
        if skills.is_empty() || count == 0 {
            continue;
        }
        let path = PathBuf::from(skills);
        // 候选就是本机默认仓库本身时无需「采用」（等同默认分支）
        if same_file(&path, &own) {
            continue;
        }
        // 本机独有的技能一条都不能丢：候选里缺任何一个就放弃这个候选
        if own_names.iter().any(|name| !path.join(name).is_dir()) {
            continue;
        }
        if best.as_ref().map(|(top, _)| count > *top).unwrap_or(true) {
            best = Some((count, path));
        }
    }
    best.map(|(_, path)| path)
}

/// 目录下的真实技能名（不算链接、必须有 `SKILL.md`）。
fn real_skill_names(root: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Ok(entries) = fs::read_dir(root) else { return out };
    for entry in entries.flatten() {
        let path = entry.path();
        let real = fs::symlink_metadata(&path)
            .map(|meta| meta.is_dir() && !scan::is_link_entry(&path, &meta) && path.join("SKILL.md").is_file())
            .unwrap_or(false);
        if real {
            if let Some(name) = path.file_name().map(|value| value.to_string_lossy().to_string()) {
                out.push(name);
            }
        }
    }
    out
}

/// 真身目录是否来自**外部共用仓库**（`skillsDir` 指向别处，如 AgentHub 的
/// `.agent_skills/skills`）。
///
/// ── 这个判断为什么必须存在 ──────────────────────────────────
/// 共用真身之后，「删除技能」若照旧把 `skills_dir()/<name>` 搬进本机回收站，
/// 就等于从 AgentHub 的仓库里把技能搬走了 —— 用户的原话是「不想动已有资源」。
/// 所以共享模式下删除只收敛本机这一侧：摘挂载、删台账、立墓碑，真身原地不动。
pub fn is_shared_dir() -> bool {
    !same_file(&skills_dir(), &hub_dir().join("skills"))
}

pub fn reports_dir() -> PathBuf {
    hub_dir().join("reports")
}

pub fn ensure_hub() -> Result<PathBuf, String> {
    let root = hub_dir();
    for dir in [root.clone(), skills_dir(), trash_dir(), reports_dir()] {
        fs::create_dir_all(&dir).map_err(|error| format!("创建目录失败 {}：{error}", dir.display()))?;
    }
    Ok(root)
}

fn manifest_file() -> PathBuf {
    hub_dir().join("manifest.json")
}

fn conflicts_file() -> PathBuf {
    hub_dir().join("conflicts.json")
}

/// 当前时间（毫秒）。避开 chrono，时区无关的计算都用它。
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis() as i64)
        .unwrap_or(0)
}

/// 台账里的时间戳形态（ISO-8601 本地时间，人能读、也能排序）。
pub fn now_iso() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn stamp_for_name() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M%S").to_string()
}

/// 原子写：同目录 tmp（带 pid）→ 写满 → fsync → 删旧 → rename。
pub fn write_atomic(path: &Path, contents: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("创建目录失败 {}：{error}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    {
        let mut file = fs::File::create(&tmp).map_err(|error| format!("写入失败 {}：{error}", tmp.display()))?;
        file.write_all(contents.as_bytes())
            .map_err(|error| format!("写入失败 {}：{error}", tmp.display()))?;
        file.flush().map_err(|error| format!("刷盘失败 {}：{error}", tmp.display()))?;
        file.sync_all().map_err(|error| format!("刷盘失败 {}：{error}", tmp.display()))?;
    }
    // Windows 上 rename 到已存在文件会失败，先删目标；失败时顺手清 tmp，
    // 否则目录里会留下一堆 `.tmp.1234` 残骸。
    if path.exists() {
        if let Err(error) = fs::remove_file(path) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("替换失败 {}：{error}", path.display()));
        }
    }
    fs::rename(&tmp, path).map_err(|error| {
        let _ = fs::remove_file(&tmp);
        format!("落盘失败 {}：{error}", path.display())
    })
}

// ─── manifest ────────────────────────────────────────────────

/// 读台账。文件不存在 / 解析失败一律给空台账 —— 报错会让整个页面打不开，
/// 而空台账至少能让用户从「重新扫描」开始自救。
pub fn load_manifest() -> Value {
    let empty = || {
        json!({
            "version": MANIFEST_VERSION,
            "updatedAt": Value::Null,
            "skills": {},
            "deleted": {},
        })
    };
    let text = match fs::read_to_string(manifest_file()) {
        Ok(value) => value,
        Err(_) => return empty(),
    };
    let mut parsed = match serde_json::from_str::<Value>(&text) {
        Ok(value) => value,
        Err(_) => return empty(),
    };
    if !parsed.is_object() {
        return empty();
    }
    if !parsed.get("skills").map(Value::is_object).unwrap_or(false) {
        parsed["skills"] = json!({});
    }
    if !parsed.get("deleted").map(Value::is_object).unwrap_or(false) {
        parsed["deleted"] = json!({});
    }
    parsed
}

pub fn save_manifest(manifest: &Value) -> Result<(), String> {
    let mut next = manifest.clone();
    if !next.is_object() {
        return Err("台账必须是 JSON 对象".to_string());
    }
    next["version"] = json!(MANIFEST_VERSION);
    next["updatedAt"] = json!(now_iso());
    let text = serde_json::to_string_pretty(&next).map_err(|error| format!("台账序列化失败：{error}"))?;
    write_atomic(&manifest_file(), &text)
}

/// 「共用真身仓库」：真身目录指到现成仓库时，把对方台账**当成初始清单**并进本机。
///
/// ── 为什么需要这一步 ────────────────────────────────────────
/// 把 `skillsDir` 指到 AgentHub 的 `.agent_skills/skills` 之后，真身不复制、两个
/// 软件共用同一批目录；但「这些技能叫什么、挂在哪」记在对方那本 manifest 里。
/// 不镜像过来的话，本机看到的是 108 个「中央未登记 / 未挂载」—— 用户得手点
/// 108 次「纳管」。
///
/// ── 边界（重要）─────────────────────────────────────────────
/// * **真身共用且可写**：技能目录本身是两边共用的，本机新增技能直接写进
///   `skills_dir()`（即对方仓库的 `skills/`），不复制一份。
/// * **台账各管各的**：本机只**读**对方 manifest 做首次认领，之后所有写入（解除
///   登记、删条目、墓碑）都落在本机台账 —— 绝不回写对方的 `manifest.json`，
///   否则两边会互相覆盖，AgentHub 一升级就全乱。
/// * 只增不删：对方删掉的技能本机不会跟着消失（删除在本机是显式动作 + 墓碑）。
/// * 首次认领连挂载一起抄，之后挂载也归本机管：不这样做的话「解除登记」会在
///   下一次检测里被对方的记录复活。
/// * `health` 不抄：那是对方的检测结果，本机自己算。
/// * 每次检测都跑一遍，所以对方新增技能 / 新挂载会自动补进来 —— 这正是「对方更新
///   了也不受影响」的落地方式。
pub fn mirror_shared_ledger() -> usize {
    use serde_json::map::Entry;

    let skills = skills_dir();
    let Some(parent) = skills.parent() else { return 0 };
    let external = parent.join("manifest.json");
    if !external.is_file() {
        return 0;
    }
    // 默认布局下 `skillsDir` 就在自己仓库里，那本 manifest 就是自己的，没什么可镜像
    if same_file(&external, &manifest_file()) {
        return 0;
    }
    let Ok(text) = fs::read_to_string(&external) else { return 0 };
    let Ok(source) = serde_json::from_str::<Value>(&text) else { return 0 };
    let Some(source_skills) = source.get("skills").and_then(Value::as_object) else { return 0 };

    let mut manifest = load_manifest();
    let mut changed = 0usize;
    let dead = manifest.get("deleted").and_then(Value::as_object).cloned().unwrap_or_default();
    if let Some(slot) = manifest.get_mut("skills").and_then(Value::as_object_mut) {
        for (name, incoming) in source_skills {
            if !incoming.is_object() {
                continue;
            }
            // 本机删过的技能不镜像回来：删除是显式动作，墓碑就是给它立的路障
            if dead.contains_key(name) {
                continue;
            }
            match slot.entry(name.clone()) {
                Entry::Vacant(row) => {
                    // 首次认领：连挂载一起抄。之后本机自己管 —— 否则「解除登记」
                    // 会在下一次检测里被对方的记录复活。
                    let mut copy = incoming.clone();
                    if let Some(map) = copy.as_object_mut() {
                        map.remove("health");
                    }
                    row.insert(copy);
                    changed += 1;
                }
                Entry::Occupied(mut row) => {
                    // 已有条目：只补来源（纯追加的元数据），不补挂载
                    let local = row.get_mut();
                    changed += merge_records(local, incoming, "sources", |item| {
                        format!("{}\u{0}{}", field(item, "tool"), field(item, "originalName"))
                    });
                }
            }
        }
    }
    // 墓碑也镜像：对方删过的技能，本机不该在下一次扫描里又把它「发现」回来
    if let Some(dead) = source.get("deleted").and_then(Value::as_object) {
        if let Some(slot) = manifest.get_mut("deleted").and_then(Value::as_object_mut) {
            for (name, mark) in dead {
                if !slot.contains_key(name) {
                    slot.insert(name.clone(), mark.clone());
                    changed += 1;
                }
            }
        }
    }
    if changed > 0 {
        let _ = save_manifest(&manifest);
    }
    changed
}

/// 两个路径是否指向同一处。Windows 上 junction / 符号链接必须先解析再比，
/// 否则「同一批文件的两个写法」会被判成两处。
fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn field(row: &Value, key: &str) -> String {
    row.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

/// 按 `identity` 去重，把 `incoming` 里的某类记录补进 `local`（只增不删）。返回补了几条。
fn merge_records<F>(local: &mut Value, incoming: &Value, key: &str, identity: F) -> usize
where
    F: Fn(&Value) -> String,
{
    let Some(items) = incoming.get(key).and_then(Value::as_array) else { return 0 };
    if items.is_empty() {
        return 0;
    }
    let Some(map) = local.as_object_mut() else { return 0 };
    let slot = map.entry(key.to_string()).or_insert_with(|| json!([]));
    if !slot.is_array() {
        *slot = json!([]);
    }
    let Some(list) = slot.as_array_mut() else { return 0 };
    let mut added = 0usize;
    for item in items {
        let id = identity(item);
        if list.iter().any(|row| identity(row) == id) {
            continue;
        }
        list.push(item.clone());
        added += 1;
    }
    added
}

/// 台账里的某个技能（不可变借用，找不到给 `Null`）。
pub fn manifest_skill<'a>(manifest: &'a Value, name: &str) -> &'a Value {
    manifest
        .get("skills")
        .and_then(Value::as_object)
        .and_then(|map| map.get(name))
        .unwrap_or(&Value::Null)
}

fn push_history(entry: &mut Value, action: &str, detail: &str) {
    if !entry.is_object() {
        return;
    }
    let list = entry
        .as_object_mut()
        .map(|map| {
            map.entry("mergeHistory".to_string())
                .or_insert_with(|| json!([]))
        })
        .and_then(Value::as_array_mut);
    if let Some(items) = list {
        items.push(json!({ "at": now_iso(), "action": action, "detail": detail }));
        // 留最近 50 条：技能详情页只展示历史，无限增长会让台账变成日志
        if items.len() > 50 {
            let overflow = items.len() - 50;
            items.drain(0..overflow);
        }
    }
}

/// 把来源并进已存在的记录（L1 合并时）。
pub fn merge_sources(entry: &mut Value, sources: &[Value]) {
    if !entry.is_object() {
        return;
    }
    let existing = entry
        .as_object_mut()
        .map(|map| map.entry("sources".to_string()).or_insert_with(|| json!([])))
        .and_then(Value::as_array_mut);
    let Some(items) = existing else { return };
    for source in sources {
        let tool = source.get("tool").and_then(Value::as_str).unwrap_or("");
        let name = source.get("name").and_then(Value::as_str).unwrap_or("");
        let dup = items.iter().any(|item| {
            item.get("tool").and_then(Value::as_str) == Some(tool)
                && item.get("originalName").and_then(Value::as_str) == Some(name)
        });
        if dup {
            continue;
        }
        items.push(json!({
            "tool": tool,
            "originalName": name,
            "firstSeen": now_iso(),
        }));
    }
}

/// 收纳一个技能：整目录复制进中央，按**中央副本实算**哈希落账。
///
/// ── 为什么哈希要重算 ────────────────────────────────────────
/// 扫描时算的是源侧哈希。源目录里可能有链接（扫描层不跟链接进哈希），复制
/// 之后链接变成实目录，两份哈希就不同了 —— 台账记旧值的话，下一轮同步会把
/// 这份内容永远判成冲突。落账用实算值，比较才收敛。
pub fn import_skill(entry: &Value) -> Result<Value, String> {
    ensure_hub()?;
    let name = entry.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if name.is_empty() {
        return Err("技能名为空".to_string());
    }
    let source_dir = PathBuf::from(entry.get("dir").and_then(Value::as_str).unwrap_or(""));
    if !source_dir.is_dir() {
        return Err(format!("来源目录不存在：{}", source_dir.display()));
    }
    let dest = skills_dir().join(&name);
    let incoming_hash = entry.get("treeHash").and_then(Value::as_str).unwrap_or("");
    let mut manifest = load_manifest();

    if dest.exists() {
        let old = manifest_skill(&manifest, &name).clone();
        // ── 「纳管」：目录已在中央、台账里却没有这条记录 ──────────
        //
        // 这是 `plan::adopt` 唯一会走到的分支（它的 `dir` 就是
        // `skills_dir()/<name>`，所以 `dest` 必然已存在）。原先这里直接落到
        // 下面的 `conflict` 出口：`old` 是 Null → `old_hash` 为空串 → 与
        // `incoming_hash` 不等 → 返回「中央已存在同名不同内容的技能」。
        // `adopt` 又只判 `Ok(_)` 就当成功，于是界面报「已纳入台账」、台账里
        // 一条没写，下一轮扫描又把它当「中央未登记」列出来 —— 2026-12-13
        // 用户报的「删了技能、仪表盘有提示、去收纳页什么都没有」正是这条链。
        //
        // 台账里**没有记录**时根本不存在「内容不同」这回事：没有旧记录可比。
        // 此时正确动作是只补台账、不复制（`dest` 已经是真身）、不判冲突。
        if !old.is_object() {
            let real_hash = scan::tree_hash_fresh(&dest);
            let record = record_from_entry(entry, &name, &real_hash, "adopt");
            if let Some(map) = manifest.get_mut("skills").and_then(Value::as_object_mut) {
                map.insert(name.clone(), record);
            }
            // 纳管 = 用户明确要它回来，墓碑必须清掉
            if let Some(map) = manifest.get_mut("deleted").and_then(Value::as_object_mut) {
                map.remove(&name);
            }
            save_manifest(&manifest)?;
            return Ok(json!({ "action": "adopted", "name": name, "treeHash": real_hash }));
        }
        let old_hash = old.get("treeHash").and_then(Value::as_str).unwrap_or("");
        if !incoming_hash.is_empty() && old_hash == incoming_hash {
            // 同内容：只补来源记录
            if let Some(slot) = manifest
                .get_mut("skills")
                .and_then(Value::as_object_mut)
                .and_then(|map| map.get_mut(&name))
            {
                let sources = entry.get("sources").and_then(Value::as_array).cloned().unwrap_or_default();
                merge_sources(slot, &sources);
            }
            save_manifest(&manifest)?;
            return Ok(json!({ "action": "source-added", "name": name }));
        }
        return Ok(json!({
            "action": "conflict",
            "name": name,
            "message": "中央已存在同名不同内容的技能",
        }));
    }

    copy_dir_all(&source_dir, &dest)?;
    // 写入后立刻读：必须绕过缓存（写入前刚比对过两边哈希）。
    let real_hash = scan::tree_hash_fresh(&dest);
    let record = record_from_entry(entry, &name, &real_hash, "import");
    if let Some(map) = manifest.get_mut("skills").and_then(Value::as_object_mut) {
        map.insert(name.clone(), record);
    }
    // 重新收纳 = 用户明确要它回来，墓碑必须清掉，否则下一轮扫描又跳过它
    if let Some(map) = manifest.get_mut("deleted").and_then(Value::as_object_mut) {
        map.remove(&name);
    }
    save_manifest(&manifest)?;
    Ok(json!({ "action": "imported", "name": name, "treeHash": real_hash }))
}

/// 由扫描条目拼一条台账记录。
///
/// ── 为什么要抽成函数（2026-12-13）─────────────────────────────
/// 「复制进中央」与「中央已有目录、只补台账」（纳管）写的是**同一个结构**：
/// 名字 / 描述 / 版本 / 树哈希 / 来源 / 挂载 / 历史。原先只有复制那条路径有
/// 这段拼装，纳管只能绕道 `import_skill` 的复制分支 —— 而那条分支的前提是
/// `dest` 不存在，纳管时 `dest` 恰恰已存在，于是恒落到「同名不同内容」。抽出
/// 来共用，纳管与收纳写出的台账就不会再是两份不一样的东西。
///
/// `action` 只影响历史里那一句说明（`import` = 收纳自某处，`adopt` = 就地纳管），
/// 记录的其他字段与它无关。
fn record_from_entry(entry: &Value, name: &str, real_hash: &str, action: &str) -> Value {
    let sources: Vec<Value> = entry
        .get("sources")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|source| {
            json!({
                "tool": source.get("tool").and_then(Value::as_str).unwrap_or(""),
                "originalName": source.get("name").and_then(Value::as_str).unwrap_or(""),
                "firstSeen": now_iso(),
            })
        })
        .collect();
    let source_text = sources
        .iter()
        .map(|source| {
            format!(
                "{}:{}",
                source.get("tool").and_then(Value::as_str).unwrap_or("?"),
                source.get("originalName").and_then(Value::as_str).unwrap_or("?")
            )
        })
        .collect::<Vec<String>>()
        .join(", ");
    let detail = if action == "adopt" {
        format!("就地纳管（中央已有真身，{source_text}）")
    } else {
        format!("收纳自 {source_text}")
    };
    json!({
        "name": name,
        "skillName": entry.get("skillName").and_then(Value::as_str).unwrap_or(name),
        "description": entry.get("description").and_then(Value::as_str).unwrap_or(""),
        "version": entry.get("version").and_then(Value::as_str).unwrap_or(""),
        "treeHash": real_hash,
        "sources": sources,
        "mounts": [],
        "mergeHistory": [{
            "at": now_iso(),
            "action": action,
            "detail": detail,
        }],
    })
}

/// 登记一处挂载（幂等：同一路径只留一条）。
pub fn set_mount(skill: &str, tool_id: &str, link_path: &Path, kind: &str, enabled: bool) -> Result<(), String> {
    let mut manifest = load_manifest();
    let Some(entry) = manifest
        .get_mut("skills")
        .and_then(Value::as_object_mut)
        .and_then(|map| map.get_mut(skill))
    else {
        return Ok(());
    };
    let path_key = scan::path_key(link_path);
    let mounts = entry
        .as_object_mut()
        .map(|map| map.entry("mounts".to_string()).or_insert_with(|| json!([])))
        .and_then(Value::as_array_mut);
    let Some(items) = mounts else { return Ok(()) };
    let name = link_path
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| skill.to_string());
    if let Some(slot) = items.iter_mut().find(|item| {
        item.get("path")
            .and_then(Value::as_str)
            .map(|text| scan::path_key(Path::new(text)) == path_key)
            .unwrap_or(false)
    }) {
        slot["tool"] = json!(tool_id);
        slot["name"] = json!(name);
        slot["path"] = json!(link_path.to_string_lossy());
        slot["type"] = json!(kind);
        slot["enabled"] = json!(enabled);
    } else {
        items.push(json!({
            "tool": tool_id,
            "name": name,
            "path": link_path.to_string_lossy(),
            "type": kind,
            "enabled": enabled,
        }));
    }
    push_history(
        entry,
        if enabled { "mount" } else { "unmount" },
        &format!("{tool_id}:{name} → {}", link_path.display()),
    );
    save_manifest(&manifest)
}

/// 摘掉一条挂载记录（中央真身还在，只是不再发布到那个位置）。
pub fn drop_mount(skill: &str, tool_id: &str, link_path: &Path) -> Result<(), String> {
    let mut manifest = load_manifest();
    let Some(entry) = manifest
        .get_mut("skills")
        .and_then(Value::as_object_mut)
        .and_then(|map| map.get_mut(skill))
    else {
        return Ok(());
    };
    let path_key = scan::path_key(link_path);
    if let Some(items) = entry.get_mut("mounts").and_then(Value::as_array_mut) {
        items.retain(|item| {
            let same_path = item
                .get("path")
                .and_then(Value::as_str)
                .map(|text| scan::path_key(Path::new(text)) == path_key)
                .unwrap_or(false);
            !same_path
        });
    }
    push_history(entry, "unmount", &format!("{tool_id} 摘除 {}", link_path.display()));
    save_manifest(&manifest)
}

// ─── 回收站 ──────────────────────────────────────────────────

/// 把目录移进回收站，返回落地路径。
///
/// ── 为什么不用「直接删」─────────────────────────────────────
/// 原位转挂载、冲突裁决的落选版本、用户手动删除 —— 这三个动作都会移除一份
/// 真实技能内容。删错了没有第二次机会（内容只有用户自己写得出来），所以
/// 一律先进回收站，保留 `trashDays` 天。
pub fn to_trash(path: &Path, name: &str) -> Result<PathBuf, String> {
    ensure_hub()?;
    let ts = stamp_for_name();
    let mut dest = trash_dir().join(format!("{name}.{ts}"));
    let mut index = 1;
    while dest.exists() {
        dest = trash_dir().join(format!("{name}.{ts}-{index}"));
        index += 1;
    }
    match fs::rename(path, &dest) {
        Ok(()) => Ok(dest),
        Err(_) => {
            // 跨盘（EXDEV）：rename 不行就复制后删源
            copy_dir_all(path, &dest)?;
            remove_dir_all(path)?;
            Ok(dest)
        }
    }
}

fn remove_dir_all(path: &Path) -> Result<(), String> {
    if path.is_dir() {
        fs::remove_dir_all(path).map_err(|error| format!("删除目录失败 {}：{error}", path.display()))
    } else if path.exists() {
        fs::remove_file(path).map_err(|error| format!("删除文件失败 {}：{error}", path.display()))
    } else {
        Ok(())
    }
}

/// 回收站条目：原名 / 落地路径 / 时间 / 体积 / 剩余天数。
pub fn list_trash(trash_days: i64) -> Vec<Value> {
    let mut rows: Vec<Value> = Vec::new();
    let entries = match fs::read_dir(trash_dir()) {
        Ok(value) => value,
        Err(_) => return rows,
    };
    let now = now_ms();
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let file_name = entry.file_name().to_string_lossy().to_string();
        let original = name_from_trash(&file_name);
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(now);
        // 保留期从「移入回收站」算起。`to_trash` 用 rename，mtime 留在源文件上；
        // 拿它当删除时间，刚删的旧技能会立刻显示「还剩 0 天」并被清掉。
        // 老条目没有合法 stamp 才回退到 mtime。
        let trashed_ms = trash_stamp_ms(&file_name).unwrap_or(mtime_ms);
        let age_days = ((now - trashed_ms).max(0) as f64 / 86_400_000.0).floor() as i64;
        rows.push(json!({
            "file": file_name,
            "name": original,
            "path": path.to_string_lossy(),
            "mtimeMs": trashed_ms,
            "size": if meta.is_dir() { scan::dir_size(&path) } else { meta.len() },
            "ageDays": age_days,
            "daysLeft": (trash_days - age_days).max(0),
        }));
    }
    rows.sort_by(|a, b| {
        b.get("mtimeMs").and_then(Value::as_i64).unwrap_or(0)
            .cmp(&a.get("mtimeMs").and_then(Value::as_i64).unwrap_or(0))
    });
    rows
}

/// 清理过期回收站，返回清掉的条数。
pub fn purge_trash(trash_days: i64) -> usize {
    let mut removed = 0usize;
    for row in list_trash(trash_days) {
        let days_left = row.get("daysLeft").and_then(Value::as_i64).unwrap_or(1);
        if days_left > 0 {
            continue;
        }
        let path = PathBuf::from(row.get("path").and_then(Value::as_str).unwrap_or(""));
        if path.exists() && remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// 清空回收站（不管是否过期），返回清掉的条数。
///
/// ── 为什么和 `purge_trash` 分成两个函数 ──────────────────────
/// `purge_trash` 是「按保留天数扫过期」的定时动作：同步流程每轮顺手调用一次
/// （见 `plan.rs`），早一天都不该删。而设置页「危险区 · 清空」的语义是
/// **用户此刻就要这里全空**，跟保留天数无关。把两者合并成一个函数，要么定时
/// 清理会越权删掉未过期内容，要么「清空」点了半天什么都不消失 —— 后者正是
/// 之前「点了没反应」那类反馈的来源。
pub fn empty_trash() -> usize {
    let mut removed = 0usize;
    let entries = match fs::read_dir(trash_dir()) {
        Ok(value) => value,
        Err(_) => return removed,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// 回收站目录名尾部的删除戳（`YYYYMMDD-HHMMSS[-序号]`）。
///
/// 技能名允许含点号，所以只认最后一段且严格校验形态；用户手放进去的、
/// 老版本留下的条目返回 `None`，调用方据此回退到目录 mtime，不做猜测。
fn trash_stamp(file: &str) -> Option<&str> {
    let tail = file.rsplit_once('.')?.1;
    let mut segments = tail.split('-');
    let date = segments.next()?;
    let clock = segments.next()?;
    if date.len() != 8 || !date.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if clock.len() != 6 || !clock.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // 余下只允许一个纯数字序号（同名同秒删除时的去重后缀）
    if !segments.all(|extra| !extra.is_empty() && extra.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    Some(tail)
}

/// 「移入回收站」的时刻（本地时间 → Unix 毫秒）。
///
/// ── 为什么不能拿目录 mtime 当删除时间 ──────────────────────
/// `to_trash` 用 `fs::rename`，它保留源目录的 mtime。一个 11 月初改过、今天
/// 才删的技能，mtime 还是 11 月初 —— 按它算保留期，刚删就会显示「还剩 0 天」，
/// 下一次同步直接被清掉。目录名里的 stamp 才是删除那一刻写的，必须用它。
fn trash_stamp_ms(file: &str) -> Option<i64> {
    use chrono::TimeZone;
    let stamp = trash_stamp(file)?;
    // 解析前去掉可能的 `-序号`，只留 YYYYMMDD-HHMMSS
    let base = stamp.split('-').take(2).collect::<Vec<_>>().join("-");
    let naive = chrono::NaiveDateTime::parse_from_str(&base, "%Y%m%d-%H%M%S").ok()?;
    chrono::Local
        .from_local_datetime(&naive)
        .single()
        .map(|value| value.timestamp_millis())
}

/// 从回收站条目名还原技能名（`<name>.<ts>` 或 `<name>.<ts>-<n>`）。
///
/// ── 为什么不用 `file.split('.').next()` ────────────────────
/// 技能名允许含点号（`pdf.tools`、`v1.2.helper` 都见过）。按第一个点切会把
/// `pdf.tools.20261125-120000` 还原成 `pdf` —— 名字被截断，还原出来的目录
/// 与台账对不上。交给 [`trash_stamp`] 从末尾切并校验形态。
fn name_from_trash(file: &str) -> String {
    match file.rsplit_once('.') {
        Some((head, _)) if trash_stamp(file).is_some() => head.to_string(),
        // 形态对不上：原样当名字，不做猜测
        _ => file.to_string(),
    }
}

/// 从回收站还原：回到中央真身目录并补回台账记录。
pub fn restore_trash(file: &str) -> Result<Value, String> {
    ensure_hub()?;
    let file = file.trim();
    if file.is_empty() || file.contains('/') || file.contains('\\') || file.contains("..") {
        return Err("非法的回收站条目".to_string());
    }
    let source = trash_dir().join(file);
    if !source.exists() {
        return Err("回收站里没有这一项".to_string());
    }
    let name = name_from_trash(file);
    let dest = skills_dir().join(&name);
    if dest.exists() {
        return Err(format!("中央已有同名技能「{name}」，先删掉它再还原"));
    }
    match fs::rename(&source, &dest) {
        Ok(()) => {}
        Err(_) => {
            copy_dir_all(&source, &dest)?;
            remove_dir_all(&source)?;
        }
    }
    // 刚从回收站搬回来：绕过缓存，现场读一遍。
    let hash = scan::tree_hash_fresh(&dest);
    let parsed = scan::parse_skill_md(&dest).ok();
    let mut manifest = load_manifest();
    let record = json!({
        "name": name,
        "skillName": parsed.as_ref().map(|item| item.name.clone()).filter(|text| !text.trim().is_empty()).unwrap_or_else(|| name.clone()),
        "description": parsed.as_ref().map(|item| item.description.clone()).unwrap_or_default(),
        "version": parsed.as_ref().map(|item| item.version.clone()).unwrap_or_default(),
        "treeHash": hash,
        "sources": [],
        "mounts": [],
        "mergeHistory": [{ "at": now_iso(), "action": "restore", "detail": "从回收站还原" }],
    });
    if let Some(map) = manifest.get_mut("skills").and_then(Value::as_object_mut) {
        map.insert(name.clone(), record);
    }
    if let Some(map) = manifest.get_mut("deleted").and_then(Value::as_object_mut) {
        map.remove(&name);
    }
    save_manifest(&manifest)?;
    Ok(json!({ "name": name }))
}

// ─── 墓碑 ────────────────────────────────────────────────────

pub fn tombstone(name: &str, reason: &str) -> Result<(), String> {
    let mut manifest = load_manifest();
    if let Some(map) = manifest.get_mut("deleted").and_then(Value::as_object_mut) {
        map.insert(name.to_string(), json!({ "at": now_iso(), "reason": reason }));
    }
    save_manifest(&manifest)
}

pub fn is_deleted(manifest: &Value, name: &str) -> bool {
    manifest
        .get("deleted")
        .and_then(Value::as_object)
        .map(|map| map.contains_key(name))
        .unwrap_or(false)
}

/// 墓碑的落碑时刻（毫秒）。`deleted[name].at` 是 `now_iso()` 写的 RFC3339；
/// 老数据可能缺 `at`（例如 2026-12 之前手工写进去的 `dist`），返回 `None`。
pub fn tombstone_ms(manifest: &Value, name: &str) -> Option<i64> {
    let at = manifest.get("deleted")?.get(name)?.get("at")?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|moment| moment.timestamp_millis())
}

/// 「先前删掉、之后又被装回来」—— 墓碑里有名字，但磁盘上这一份的 mtime
/// **晚于**落碑时刻。
///
/// ── 为什么需要这个判据（2026-12-13 报障）──────────────────────
/// 用户原话：「我通过 workbuddy 添加了一个新 skills，agent2api 现在没有识别
/// 出这个技能，一点提示都没有」。
///
/// 现场：用户在 Agent2API 里删掉 `wmpf-miniapp-workbench`（立墓碑
/// 15:20:00），四小时后 WorkBuddy 把同一个技能重装回 `~/.workbuddy/skills`
/// （`_user_meta.json` 的 `installedAt` = 19:23:07）。`is_deleted()` 只看
/// 「名字在不在墓碑里」，看不见时间 —— 于是把这份**新装的**当成「用户说过
/// 不要的那个」，整条链路（去重、孤儿、待办、提示数）全部静默忽略。
///
/// 判据：墓碑记录的是「那一刻的决定」，不是永久禁令。磁盘上出现比墓碑更晚
/// 的实体，只有一个合理解释 —— 用户改主意了，只是没在本程序里点「恢复」。
/// 这种情况必须让他看见、并且能一键收回，而不是无声丢掉。
///
/// 反过来说，`mtime` **早于**墓碑的条目仍是「删除没清干净」的残留（见
/// `dist` / `electron-app-uninstall-selfheal` 那两条悬空链接），继续按墓碑
/// 挡掉，不反复骚扰。
pub fn revived_after_tombstone(manifest: &Value, skill: &Value) -> bool {
    let name = skill.get("name").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() {
        return false;
    }
    let Some(at) = tombstone_ms(manifest, name) else {
        return false;
    };
    let mtime = skill.get("mtimeMs").and_then(Value::as_i64).unwrap_or(0);
    mtime > at
}

// ─── 冲突队列 ────────────────────────────────────────────────

pub fn load_conflicts() -> Vec<Value> {
    let text = match fs::read_to_string(conflicts_file()) {
        Ok(value) => value,
        Err(_) => return Vec::new(),
    };
    let parsed = match serde_json::from_str::<Value>(&text) {
        Ok(value) => value,
        Err(_) => return Vec::new(),
    };
    parsed
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|item| !item.get("resolved").and_then(Value::as_bool).unwrap_or(false))
        .collect()
}

pub fn save_conflicts(items: &[Value]) -> Result<(), String> {
    ensure_hub()?;
    let payload = json!({ "items": items });
    let text = serde_json::to_string_pretty(&payload).map_err(|error| format!("冲突序列化失败：{error}"))?;
    write_atomic(&conflicts_file(), &text)
}

/// 插入一条待裁决（同 id 已存在就不重复插）。
pub fn upsert_conflict(item: Value) -> Result<(), String> {
    let id = item.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    if id.is_empty() {
        return Ok(());
    }
    let mut items = load_conflicts();
    if items.iter().any(|existing| existing.get("id").and_then(Value::as_str) == Some(&id)) {
        return Ok(());
    }
    let mut record = item;
    record["at"] = json!(now_iso());
    items.push(record);
    save_conflicts(&items)
}

pub fn drop_conflict(id: &str) -> Result<(), String> {
    let items: Vec<Value> = load_conflicts()
        .into_iter()
        .filter(|item| item.get("id").and_then(Value::as_str) != Some(id))
        .collect();
    save_conflicts(&items)
}

/// 用本轮的扫描结果刷新「哪些冲突还成立」：不再成立的自动消失，
/// `norm` 类保留到人裁决为止（名称归一的关系不会因为一轮同步而消失）。
pub fn prune_conflicts(active_ids: &[String]) -> Result<Vec<Value>, String> {
    let kept: Vec<Value> = load_conflicts()
        .into_iter()
        .filter(|item| {
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
            if kind == "norm" {
                return true;
            }
            let id = item.get("id").and_then(Value::as_str).unwrap_or("");
            active_ids.iter().any(|active| active == id)
        })
        .collect();
    save_conflicts(&kept)?;
    Ok(kept)
}

// ─── 日报 ────────────────────────────────────────────────────

pub fn write_report(body: &str) -> Result<String, String> {
    ensure_hub()?;
    let file = format!("sync-{}.md", stamp_for_name());
    write_atomic(&reports_dir().join(&file), body)?;
    Ok(file)
}

pub fn list_reports(limit: usize) -> Vec<Value> {
    let mut rows: Vec<Value> = Vec::new();
    let entries = match fs::read_dir(reports_dir()) {
        Ok(value) => value,
        Err(_) => return rows,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = match fs::metadata(&path) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0);
        rows.push(json!({
            "file": entry.file_name().to_string_lossy(),
            "mtimeMs": mtime_ms,
            "size": meta.len(),
        }));
    }
    rows.sort_by(|a, b| {
        b.get("mtimeMs").and_then(Value::as_i64).unwrap_or(0)
            .cmp(&a.get("mtimeMs").and_then(Value::as_i64).unwrap_or(0))
    });
    rows.truncate(limit);
    rows
}

pub fn read_report(file: &str) -> Result<String, String> {
    let file = file.trim();
    if file.is_empty() || file.contains('/') || file.contains('\\') || file.contains("..") {
        return Err("非法的报告名".to_string());
    }
    fs::read_to_string(reports_dir().join(file)).map_err(|error| format!("读取报告失败：{error}"))
}

// ─── 目录工具 ────────────────────────────────────────────────

/// 递归复制目录（不跟符号链接 —— 挂载产物不能连带复制，那会把真身复制成副本）。
pub fn copy_dir_all(source: &Path, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|error| format!("创建目录失败 {}：{error}", dest.display()))?;
    let entries = fs::read_dir(source).map_err(|error| format!("读取目录失败 {}：{error}", source.display()))?;
    for entry in entries.flatten() {
        let from = entry.path();
        let to = dest.join(entry.file_name());
        let meta = match fs::symlink_metadata(&from) {
            Ok(value) => value,
            Err(_) => continue,
        };
        if scan::is_link_entry(&from, &meta) {
            // 链接不复制：目标内容由中央真身负责，抄一份链接只会指回原处。
            // 用 `is_link` 而不是 `file_type().is_symlink()` —— junction 认不出来。
            continue;
        }
        if meta.is_dir() {
            copy_dir_all(&from, &to)?;
        } else {
            fs::copy(&from, &to)
                .map_err(|error| format!("复制失败 {}：{error}", from.display()))?;
        }
    }
    Ok(())
}

/// 目录第一层的技能目录名（迁移判断 / 命名冲突时用）。
///
/// ⚠️ **这是纯磁盘口径，不看墓碑**。想让「用户删掉的技能」不再出现（计数、
/// 待纳管、批量纳管），用 [`live_skill_names`]。
pub fn skill_names() -> Vec<String> {
    let entries = match fs::read_dir(skills_dir()) {
        Ok(value) => value,
        Err(_) => return Vec::new(),
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| {
            let path = entry.path();
            fs::symlink_metadata(&path)
                .map(|meta| meta.is_dir() && !scan::is_link_entry(&path, &meta))
                .unwrap_or(false)
        })
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

/// 中央库里的技能名，**排除墓碑里的那些**。
///
/// ── 为什么必须有这个版本（2026-12-13）──────────────────────────
/// 共用真身时（`skillsDir` → AgentHub 的 `.agent_skills/skills`）删除只收敛
/// 本机这一侧：真身留在共享仓库原地（对方还要用），本机台账删条目 + 立墓碑。
/// 于是 `skill_names()` 的纯磁盘扫描**照样能数到它** —— 用户删了一个技能，
/// 仪表盘「中央技能库」反而从 108 变成 109（多出来的正是刚删的那个），
/// 副标题「来自 108 份原始副本」与它并列时自相矛盾。
///
/// 墓碑是「本机主动放弃这条」的唯一凭据，凡是要回答「本机现在有几个技能 /
/// 还有哪些没登记 / 该纳管哪些」的地方，一律走这个函数。
///
/// 需要「磁盘上到底有什么」时（迁移、目录对账）才用 [`skill_names`]。
pub fn live_skill_names() -> Vec<String> {
    let manifest = load_manifest();
    skill_names()
        .into_iter()
        .filter(|name| !is_deleted(&manifest, name))
        .collect()
}

/// 台账键集合（`Map` 便于按需查）。
pub fn manifest_names(manifest: &Value) -> Map<String, Value> {
    manifest
        .get("skills")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn trash_stamp_accepts_only_well_formed_tail() {
        assert_eq!(
            trash_stamp("pdf.tools.20261125-120000"),
            Some("20261125-120000")
        );
        assert_eq!(
            trash_stamp("v1.2.helper.20261125-120000-2"),
            Some("20261125-120000-2")
        );
        // 技能名含点号不影响：只认最后一段
        assert_eq!(
            trash_stamp("my.2026.skill.20261125-120000"),
            Some("20261125-120000")
        );
        // 老条目 / 用户手放 / 形态不对：严格不猜
        assert_eq!(trash_stamp("legacy-skill"), None);
        assert_eq!(trash_stamp("skill.2026-11-25"), None);
        assert_eq!(trash_stamp("skill.20261125-12000x"), None);
        assert_eq!(trash_stamp("skill.20261125-120000-abc"), None);
    }

    #[test]
    fn trash_stamp_ms_uses_delete_time_not_source_mtime() {
        let naive = chrono::NaiveDateTime::parse_from_str("20261125-120000", "%Y%m%d-%H%M%S")
            .expect("测试时间戳必须合法");
        let expected = chrono::Local
            .from_local_datetime(&naive)
            .single()
            .expect("本地时间必须存在")
            .timestamp_millis();
        assert_eq!(trash_stamp_ms("skill.20261125-120000"), Some(expected));
        // 同名同秒的去重后缀不影响时刻
        assert_eq!(trash_stamp_ms("skill.20261125-120000-3"), Some(expected));
        assert_eq!(trash_stamp_ms("legacy-skill"), None);
    }

    #[test]
    fn name_from_trash_keeps_dots_in_skill_name() {
        assert_eq!(name_from_trash("pdf.tools.20261125-120000"), "pdf.tools");
        assert_eq!(name_from_trash("skill.20261125-120000-2"), "skill");
        assert_eq!(name_from_trash("legacy-skill"), "legacy-skill");
    }
}