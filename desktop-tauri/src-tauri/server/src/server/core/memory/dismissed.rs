//! 否决黑名单：记住「用户已经否掉 / 删掉的内容」，防止后台流水把它再提一遍。
//!
//! ── 为什么需要它 ────────────────────────────────────────────
//! 记忆库里「被反驳」「进回收站」「队列里被拒绝」这三件事都只作用在**已有条目**
//! 上，而自动流水（`extract` / `distill` / `consolidate`）下一轮看到的是同一批
//! 素材。素材还在，模型就会把同一条结论重新抽出来、重新蒸馏出来 —— 用户刚删掉
//! 的东西隔天又躺在待确认队列里，甚至直接被自动裁决写回 l2。用户的感觉是
//! 「删了也没用」。
//!
//! 所以这里单独记一份**内容级**的否决清单：记的是正文（归一化后），不是 id ——
//! 重新生成的条目会拿到新 id，只有正文对得上才拦得住。
//!
//! ── 记什么、不记什么 ────────────────────────────────────────
//! 记：被反驳的正文（`refute_entry`）、被删进回收站的正文（`remove`）、
//! 在待确认队列里被拒绝的蒸馏 / 合并结论（`review_resolve` / `review_reject_all`）。
//! 不记：被拒绝的 `dedup` / `supersede` / `classify` 建议 —— 拒绝「这两条合并」
//! 不等于「这条内容不要」，把正文记进来会误伤正常结论。
//!
//! ── 撤销要对称 ──────────────────────────────────────────────
//! 从回收站恢复（`restore`）、撤销「判定为错」（`unrefute_entry`）时要把对应记录
//! 摘掉，否则用户把一条记忆救回来之后，后台却还把它当「已否决」拦着。
//!
//! ── 落盘位置与上限 ──────────────────────────────────────────
//! `memory/dismissed.json`，走 `store::write_atomic`（同目录 tmp → fsync → rename）。
//! 它不是 `.md`，所以 `sync.rs` 的同步包不会带上它（跨机同步的是记忆条目，不是
//! 本机的否决偏好）。全局上限 1000 条、单个 scope 上限 200 条，超出按时间淘汰最旧的
//! —— 黑名单不能无限长大，也不能反过来把整份文件撑到每次读盘都变慢。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{config, index, model, store};

const FILE_NAME: &str = "dismissed.json";
const MAX_TOTAL: usize = 1000;
const MAX_PER_SCOPE: usize = 200;
/// 正文最多存这么多字符：足够做相似度比对，又不会让清单变成第二份记忆库。
const BODY_LIMIT: usize = 1200;

/// 一条被否决的内容。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Dismissed {
    /// 稳定句柄：界面按它移除一条记录。
    pub handle: String,
    /// 正文（截断到 [`BODY_LIMIT`]）。
    pub body: String,
    /// `index::normalize` 之后的文本，精确比对用。
    #[serde(default)]
    pub key: String,
    /// 所属项目 slug；`None` = 全局。
    #[serde(default)]
    pub project: Option<String>,
    /// 否决来源：`refuted` / `removed` / `review-reject`。
    #[serde(default)]
    pub reason: String,
    /// 原记忆 id（可空：队列里被拒绝的派生结论还没落盘，没有 id）。
    #[serde(default)]
    pub source_id: String,
    /// 记录时间（毫秒）。
    #[serde(default)]
    pub at: i64,
}

/// 预计算好 bigram 的条目：比对时不用每次重算。
struct Prepared {
    item: Dismissed,
    bigrams: Vec<u64>,
}

struct Cache {
    root: PathBuf,
    items: Arc<Vec<Dismissed>>,
    prepared: Arc<Vec<Prepared>>,
}

fn slot() -> &'static Mutex<Option<Cache>> {
    static SLOT: OnceLock<Mutex<Option<Cache>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn file() -> PathBuf {
    store::root().join(FILE_NAME)
}

/// 归一化 scope：项目 slug 或 `_global`。
fn scope_of(project: Option<&str>) -> String {
    project
        .map(store::slugify)
        .filter(|slug| slug != store::GLOBAL_SLUG)
        .unwrap_or_else(|| store::GLOBAL_SLUG.to_string())
}

fn read_items(root: &std::path::Path) -> Vec<Dismissed> {
    let Ok(text) = std::fs::read_to_string(root.join(FILE_NAME)) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    value
        .get("items")
        .and_then(|list| serde_json::from_value::<Vec<Dismissed>>(list.clone()).ok())
        .unwrap_or_default()
}

fn shingles(normalized: &str) -> Vec<u64> {
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() < 2 {
        return Vec::new();
    }
    let mut out: Vec<u64> = chars
        .windows(2)
        .map(|pair| ((pair[0] as u64) << 32) | pair[1] as u64)
        .collect();
    out.sort_unstable();
    out
}

/// 与 `mod.rs::dice_coefficient` 同口径（字符二元组 Dice 系数），只是输入换成
/// 预先排好序的哈希 bigram：比对是 O(n) 归并，不再对每个 bigram 线性找配对。
fn dice_shingles(a: &[u64], b: &[u64]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (mut i, mut j, mut hits) = (0usize, 0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                hits += 1;
                i += 1;
                j += 1;
            }
        }
    }
    2.0 * hits as f64 / (a.len() + b.len()) as f64
}

fn prepare(items: &[Dismissed]) -> Vec<Prepared> {
    items
        .iter()
        .map(|item| Prepared {
            bigrams: shingles(&item.key),
            item: item.clone(),
        })
        .collect()
}

fn snapshot() -> (Arc<Vec<Dismissed>>, Arc<Vec<Prepared>>) {
    let root = store::root();
    if let Ok(guard) = slot().lock() {
        if let Some(cache) = guard.as_ref() {
            if cache.root == root {
                return (Arc::clone(&cache.items), Arc::clone(&cache.prepared));
            }
        }
    }
    let items = read_items(&root);
    let prepared = prepare(&items);
    let items = Arc::new(items);
    let prepared = Arc::new(prepared);
    if let Ok(mut guard) = slot().lock() {
        *guard = Some(Cache {
            root,
            items: Arc::clone(&items),
            prepared: Arc::clone(&prepared),
        });
    }
    (items, prepared)
}

fn load() -> Arc<Vec<Dismissed>> {
    snapshot().0
}

fn save(items: &[Dismissed]) -> Result<(), String> {
    let payload = json!({ "version": 1, "items": items });
    let text = serde_json::to_string_pretty(&payload)
        .map_err(|error| format!("否决黑名单序列化失败：{error}"))?;
    store::write_atomic(&file(), &text)?;
    if let Ok(mut guard) = slot().lock() {
        *guard = None;
    }
    Ok(())
}

fn threshold() -> f64 {
    config::number("dedup.l2.candidateThreshold").clamp(0.3, 1.0)
}

/// 在清单里找「讲的是同一件事」的那条。
///
/// 先精确比归一化文本，再按与去重同源的相似度（`mod.rs::similarity`）兜底 ——
/// 换了个说法的同一句结论也必须拦得住，否则「删掉 → 换个措辞再提」就绕过去了。
pub fn find(body: &str) -> Option<Dismissed> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    let clipped = model::truncate_chars(trimmed, BODY_LIMIT);
    let key = index::normalize(&clipped);
    if key.is_empty() {
        return None;
    }
    let limit = threshold();
    // `similarity = (dice + edit) / 2`，edit <= 1，所以 dice 低于 `2*limit - 1` 时
    // 无论 edit 多高都不可能过线 —— 拿它做免费粗筛，数学上不会漏掉真命中。
    let floor = (2.0 * limit - 1.0 - 0.02).max(0.0);
    let query = shingles(&key);
    let (_, prepared) = snapshot();
    for entry in prepared.iter() {
        if !entry.item.key.is_empty() && entry.item.key == key {
            return Some(entry.item.clone());
        }
        if dice_shingles(&query, &entry.bigrams) < floor {
            continue;
        }
        // 与 `apply_derived` 同一道长度粗筛：长度差一倍以上不可能是同一件事。
        let (left, right) = (key.chars().count(), entry.item.key.chars().count());
        let (short, long) = if left < right { (left, right) } else { (right, left) };
        if short == 0 || short * 2 < long {
            continue;
        }
        if super::similarity(&clipped, &entry.item.body) >= limit {
            return Some(entry.item.clone());
        }
    }
    None
}

/// 这条内容是否已被否决（后台流水落盘前调用）。
pub fn is_dismissed(body: &str) -> bool {
    find(body).is_some()
}

pub fn count() -> usize {
    load().len()
}

/// 界面用：最近否决的在前。
pub fn list() -> Value {
    let items = load();
    let rows: Vec<Value> = items
        .iter()
        .rev()
        .map(|item| {
            json!({
                "handle": item.handle,
                "body": item.body,
                "project": item.project,
                "reason": item.reason,
                "sourceId": item.source_id,
                "at": item.at,
            })
        })
        .collect();
    json!({ "total": items.len(), "items": rows })
}

/// 记一条否决。同内容再次被否时只刷新时间与理由，不新增一条。
///
/// 返回 `true` 表示已落盘（或本来就已在清单里）。
pub fn remember(body: &str, project: Option<&str>, reason: &str, source_id: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return false;
    }
    let clipped = model::truncate_chars(trimmed, BODY_LIMIT);
    let key = index::normalize(&clipped);
    if key.is_empty() {
        return false;
    }
    let mut items = (*load()).clone();
    let now = model::now_ms();
    if let Some(hit) = find(trimmed) {
        if let Some(existing) = items.iter_mut().find(|item| item.handle == hit.handle) {
            existing.at = now;
            existing.reason = reason.to_string();
            if !source_id.is_empty() {
                existing.source_id = source_id.to_string();
            }
            if existing.key.chars().count() < key.chars().count() {
                existing.body = clipped;
                existing.key = key;
            }
            return match save(&items) {
                Ok(()) => true,
                Err(error) => {
                    crate::server::logging::log("[Memory]", &format!("否决黑名单写入失败：{error}"));
                    false
                }
            };
        }
    }
    let handle = format!("{}-{now}", &model::content_hash(&clipped)[..12]);
    let scope = scope_of(project);
    items.push(Dismissed {
        handle,
        body: clipped,
        key,
        project: if scope == store::GLOBAL_SLUG { None } else { Some(scope) },
        reason: reason.to_string(),
        source_id: source_id.to_string(),
        at: now,
    });
    enforce(&mut items);
    match save(&items) {
        Ok(()) => true,
        Err(error) => {
            crate::server::logging::log("[Memory]", &format!("否决黑名单写入失败：{error}"));
            false
        }
    }
}

/// 待确认队列里被拒绝的蒸馏 / 合并结论：正文在 `payload` 里，还没有对应条目。
pub fn remember_derived(payload: &Value, reason: &str) -> bool {
    let body = payload.get("body").and_then(Value::as_str).unwrap_or("").trim();
    if body.is_empty() {
        return false;
    }
    let project = payload.get("project").and_then(Value::as_str);
    remember(body, project, reason, "")
}

/// 批量记录（一次读盘一次写盘）：给「全部拒绝」这种一次处理几百行的路径用。
///
/// 逐条调 [`remember`] 会每行各写一次盘（含 fsync），几百行能拖出秒级停顿 ——
/// 而这条路径本来只是一次队列状态更新。这里合并成一次写。
pub fn remember_batch(entries: &[(String, Option<String>)], reason: &str) -> usize {
    let mut items = (*load()).clone();
    let now = model::now_ms();
    let mut added = 0usize;
    for (body, project) in entries {
        let trimmed = body.trim();
        if trimmed.is_empty() {
            continue;
        }
        let clipped = model::truncate_chars(trimmed, BODY_LIMIT);
        let key = index::normalize(&clipped);
        if key.is_empty() {
            continue;
        }
        if let Some(existing) = items.iter_mut().find(|item| item.key == key) {
            existing.at = now;
            existing.reason = reason.to_string();
            continue;
        }
        let handle = format!("{}-{now}", &model::content_hash(&clipped)[..12]);
        let scope = scope_of(project.as_deref());
        items.push(Dismissed {
            handle,
            body: clipped,
            key,
            project: if scope == store::GLOBAL_SLUG { None } else { Some(scope) },
            reason: reason.to_string(),
            source_id: String::new(),
            at: now,
        });
        added += 1;
    }
    if added == 0 {
        return 0;
    }
    enforce(&mut items);
    match save(&items) {
        Ok(()) => added,
        Err(error) => {
            crate::server::logging::log("[Memory]", &format!("否决黑名单批量写入失败：{error}"));
            0
        }
    }
}

/// 撤销一条否决：按原记忆 id 或正文匹配。
///
/// 只用于「恢复记忆 / 撤销判定为错」的对称清理，返回摘掉了几条。
pub fn revoke(source_id: &str, body: &str) -> usize {
    let trimmed = body.trim();
    let key = if trimmed.is_empty() {
        String::new()
    } else {
        index::normalize(&model::truncate_chars(trimmed, BODY_LIMIT))
    };
    if source_id.is_empty() && key.is_empty() {
        return 0;
    }
    let mut items = (*load()).clone();
    let before = items.len();
    items.retain(|item| {
        if !source_id.is_empty() && item.source_id == source_id {
            return false;
        }
        !(!key.is_empty() && item.key == key)
    });
    let removed = before - items.len();
    if removed == 0 {
        return 0;
    }
    match save(&items) {
        Ok(()) => removed,
        Err(error) => {
            crate::server::logging::log("[Memory]", &format!("撤销否决记录失败：{error}"));
            0
        }
    }
}

/// 界面按句柄移除一条否决（用户改变主意，允许它再被提出来）。
pub fn forget(handle: &str) -> bool {
    let mut items = (*load()).clone();
    let before = items.len();
    items.retain(|item| item.handle != handle);
    if items.len() == before {
        return false;
    }
    save(&items).is_ok()
}

/// 清空整份否决清单。
pub fn clear() -> usize {
    let removed = load().len();
    if removed == 0 {
        return 0;
    }
    match save(&[]) {
        Ok(()) => removed,
        Err(error) => {
            crate::server::logging::log("[Memory]", &format!("清空否决黑名单失败：{error}"));
            0
        }
    }
}

/// 上限约束：单 scope 超 `MAX_PER_SCOPE` 先淘汰该 scope 最旧的，再按全局上限淘汰。
fn enforce(items: &mut Vec<Dismissed>) {
    items.sort_by_key(|item| item.at);
    loop {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for item in items.iter() {
            *counts.entry(scope_of(item.project.as_deref())).or_insert(0) += 1;
        }
        let over = counts
            .into_iter()
            .find(|(_, count)| *count > MAX_PER_SCOPE)
            .map(|(scope, _)| scope);
        let Some(scope) = over else { break };
        let Some(position) = items
            .iter()
            .position(|item| scope_of(item.project.as_deref()) == scope)
        else {
            break;
        };
        items.remove(position);
    }
    while items.len() > MAX_TOTAL {
        items.remove(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_exact_and_rewritten_but_not_unrelated() {
        clear();
        assert!(remember(
            "用 npm ci 重装依赖，不要 rm -rf node_modules",
            Some("agent2api"),
            "refuted",
            "m-1"
        ));
        assert!(is_dismissed("用 npm ci 重装依赖，不要 rm -rf node_modules"));
        // 换个说法 / 多一句标点也必须拦得住
        assert!(is_dismissed("用 npm ci 重装依赖，不要 rm -rf node_modules。"));
        assert!(!is_dismissed("前端产物入库到 ui/islands，CI 会逐字节比对"));
        assert_eq!(count(), 1);
    }

    #[test]
    fn revoke_by_source_id_removes_the_record() {
        clear();
        assert!(remember("这条结论后来被推翻了，不该再被抽取出来", None, "refuted", "mem-x"));
        assert_eq!(revoke("mem-x", ""), 1);
        assert!(!is_dismissed("这条结论后来被推翻了，不该再被抽取出来"));
        assert_eq!(count(), 0);
    }

    #[test]
    fn repeated_dismissal_refreshes_instead_of_growing() {
        clear();
        assert!(remember("同一件事被否掉两次", Some("proj"), "refuted", "m-1"));
        assert!(remember("同一件事被否掉两次", Some("proj"), "removed", "m-2"));
        assert_eq!(count(), 1);
        let items = list();
        let first = items.get("items").and_then(Value::as_array).and_then(|list| list.first());
        assert_eq!(
            first.and_then(|row| row.get("reason")).and_then(Value::as_str),
            Some("removed")
        );
        assert_eq!(
            first.and_then(|row| row.get("sourceId")).and_then(Value::as_str),
            Some("m-2")
        );
    }

    #[test]
    fn enforce_caps_per_scope_and_total() {
        let build = |count: usize, project: Option<&str>, base: i64| -> Vec<Dismissed> {
            (0..count)
                .map(|index| Dismissed {
                    handle: format!("h-{base}-{index}"),
                    body: format!("条目 {base}-{index}"),
                    key: format!("条目 {base} {index}"),
                    project: project.map(str::to_string),
                    reason: "removed".to_string(),
                    source_id: String::new(),
                    at: base + index as i64,
                })
                .collect()
        };
        let mut items = build(205, Some("proj-a"), 1_000);
        items.extend(build(10, Some("proj-b"), 2_000));
        enforce(&mut items);
        let scope_a = items
            .iter()
            .filter(|item| item.project.as_deref() == Some("proj-a"))
            .count();
        assert_eq!(scope_a, MAX_PER_SCOPE, "单个 scope 必须裁到上限");
        assert_eq!(items.len(), MAX_PER_SCOPE + 10, "别的 scope 不该被连带裁掉");
        // 全局上限：跨 scope 时也只留最旧的 MAX_TOTAL 条
        let mut many: Vec<Dismissed> = Vec::new();
        for index in 0..6 {
            let project = format!("proj-{index}");
            many.extend(build(180, Some(project.as_str()), index as i64 * 10_000));
        }
        enforce(&mut many);
        assert!(many.len() <= MAX_TOTAL, "全局上限必须生效：实际 {}", many.len());
    }
}
