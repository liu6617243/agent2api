//! 存量记忆只读体检。
//!
//! 这里只生成报告，不写 Markdown、不进回收站、不改变 valid_to / dedup_status。
//! 自动归档需要另外的计划、确认和撤销链路；体检本身不得夹带写操作。

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{json, Value};

use super::model::{Layer, MemoryEntry};
use super::{index, store, MemoryKind};

const MAX_SAMPLES: usize = 50;
const MAX_NEAR_PER_GROUP: usize = 500;

fn sample(entry: &MemoryEntry) -> Value {
    json!({
        "id": entry.id,
        "title": entry.title,
        "type": entry.kind.as_str(),
        "project": entry.project,
        "path": entry.path,
        "createdAt": entry.created_at,
    })
}

/// 只校验像本系统 mem id 的引用。文件路径、`#hash`、外部 run id 都不算坏证据。
fn looks_like_memory_id(value: &str) -> bool {
    let text = value.trim();
    text.len() >= 12
        && text.chars().take(8).all(|c| c.is_ascii_digit())
        && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn looks_like_noise(body: &str) -> bool {
    let markers = [
        "=== web_search 输出",
        "=== execute_bash 输出",
        "=== file_search 输出",
        "=== grep_search 输出",
        "=== tool_search 输出",
        "toolu_",
        "search_cache",
    ];
    markers.iter().filter(|marker| body.contains(**marker)).count() >= 2
        || body.contains("=== web_search 输出")
}

fn normalized_title(entry: &MemoryEntry) -> String {
    index::normalize(&entry.title)
}

/// 标题近似只在同项目、同类型内比较，避免把跨项目关联报成可合并重复。
fn title_near_pairs(entries: &[&MemoryEntry]) -> (usize, Vec<Value>) {
    let mut groups: BTreeMap<(String, String), Vec<&MemoryEntry>> = BTreeMap::new();
    for entry in entries {
        if entry.layer != Layer::L2 || normalized_title(entry).chars().count() < 6 {
            continue;
        }
        let project = entry.project.clone().unwrap_or_else(|| store::GLOBAL_SLUG.to_string());
        groups
            .entry((project, entry.kind.as_str().to_string()))
            .or_default()
            .push(entry);
    }
    let mut count = 0usize;
    let mut samples = Vec::new();
    for ((project, kind), mut group) in groups {
        group.sort_by_key(|entry| std::cmp::Reverse(entry.updated_at));
        group.truncate(MAX_NEAR_PER_GROUP);
        for left in 0..group.len() {
            for right in (left + 1)..group.len() {
                let a = normalized_title(group[left]);
                let b = normalized_title(group[right]);
                let longer = a.chars().count().max(b.chars().count()).max(1);
                let edit = 1.0 - super::levenshtein(&a, &b) as f64 / longer as f64;
                let dice = super::dice_coefficient(&a, &b);
                if edit.max(dice) < 0.88 {
                    continue;
                }
                count += 1;
                if samples.len() < MAX_SAMPLES {
                    samples.push(json!({
                        "project": project,
                        "type": kind,
                        "score": (edit.max(dice) * 100.0).round() / 100.0,
                        "left": sample(group[left]),
                        "right": sample(group[right]),
                    }));
                }
            }
        }
    }
    (count, samples)
}

pub fn report() -> Value {
    let generated_at = crate::server::logging::now_ms();
    let all = store::load_all();
    let live: Vec<&MemoryEntry> = all.iter().filter(|entry| entry.is_trusted()).collect();
    let by_id: HashMap<&str, &MemoryEntry> = all.iter().map(|entry| (entry.id.as_str(), entry)).collect();

    // 完全重复：同项目、同类型、同内容 hash。报告冗余条数，不报告「应删哪些」。
    let mut exact_groups: BTreeMap<(String, String, String), Vec<&MemoryEntry>> = BTreeMap::new();
    for entry in &live {
        if entry.hash.trim().is_empty() || entry.kind == MemoryKind::Profile {
            continue;
        }
        let project = entry.project.clone().unwrap_or_else(|| store::GLOBAL_SLUG.to_string());
        exact_groups
            .entry((project, entry.kind.as_str().to_string(), entry.hash.clone()))
            .or_default()
            .push(entry);
    }
    let mut exact_group_count = 0usize;
    let mut exact_redundant = 0usize;
    let mut exact_samples = Vec::new();
    for ((project, kind, _), group) in exact_groups.iter().filter(|(_, group)| group.len() > 1) {
        exact_group_count += 1;
        exact_redundant += group.len() - 1;
        if exact_samples.len() < MAX_SAMPLES {
            exact_samples.push(json!({
                "project": project,
                "type": kind,
                "count": group.len(),
                "items": group.iter().map(|entry| sample(entry)).collect::<Vec<_>>(),
            }));
        }
    }

    let noise: Vec<&&MemoryEntry> = live
        .iter()
        .filter(|entry| {
            entry.layer == Layer::L1
                && entry.body.chars().count() < 2000
                && looks_like_noise(&entry.body)
        })
        .collect();
    let cold_cutoff = generated_at - 90 * 86_400_000;
    let cold: Vec<&&MemoryEntry> = live
        .iter()
        .filter(|entry| {
            entry.layer == Layer::L1
                && entry.kind == MemoryKind::Daily
                && !entry.pinned
                && !entry.starred
                && entry.created_at < cold_cutoff
                && entry.body.chars().count() < 500
        })
        .collect();

    // 证据异常：只报缺失、失效和复用异常。报告不会据此自动归档任何结论。
    let mut missing_evidence = 0usize;
    let mut inactive_evidence = 0usize;
    let mut evidence_samples = Vec::new();
    let mut evidence_sets: BTreeMap<String, Vec<&MemoryEntry>> = BTreeMap::new();
    for entry in &live {
        let mut ids = Vec::new();
        for evidence in &entry.evidence {
            let id = evidence.trim();
            if !looks_like_memory_id(id) {
                continue;
            }
            ids.push(id);
            match by_id.get(id) {
                None => missing_evidence += 1,
                Some(source) if !source.is_trusted() => inactive_evidence += 1,
                _ => continue,
            }
            if evidence_samples.len() < MAX_SAMPLES {
                evidence_samples.push(json!({
                    "entry": sample(entry),
                    "evidence": id,
                    "problem": if by_id.contains_key(id) { "inactive" } else { "missing" },
                }));
            }
        }
        ids.sort_unstable();
        ids.dedup();
        if ids.len() >= 2 {
            evidence_sets.entry(ids.join(",")).or_default().push(entry);
        }
    }
    let reused_evidence: Vec<(&String, &Vec<&MemoryEntry>)> = evidence_sets
        .iter()
        .filter(|(_, entries)| entries.len() >= 20)
        .collect();

    let mut l2_by_project: BTreeMap<String, usize> = BTreeMap::new();
    for entry in live.iter().filter(|entry| entry.layer == Layer::L2) {
        let project = entry.project.clone().unwrap_or_else(|| store::GLOBAL_SLUG.to_string());
        *l2_by_project.entry(project).or_default() += 1;
    }
    let pending_rows = index::global().review_list(Some("pending"), None, 500);
    let oldest_pending = pending_rows.iter().map(|row| row.created_at).min();
    let pending_by_kind = index::global().review_count_by_kind();
    let pending: usize = pending_by_kind.values().sum();
    let (title_near_count, title_near_samples) = title_near_pairs(&live);

    json!({
        "ok": true,
        "readOnly": true,
        "generatedAt": generated_at,
        "total": live.len(),
        "exactDuplicates": {
            "groups": exact_group_count,
            "redundant": exact_redundant,
            "items": exact_samples,
        },
        "titleNearDuplicates": { "pairs": title_near_count, "items": title_near_samples },
        "noise": {
            "count": noise.len(),
            "items": noise.iter().take(MAX_SAMPLES).map(|entry| sample(entry)).collect::<Vec<_>>(),
        },
        "coldCandidates": {
            "count": cold.len(),
            "olderThanDays": 90,
            "maxBodyChars": 500,
            "items": cold.iter().take(MAX_SAMPLES).map(|entry| sample(entry)).collect::<Vec<_>>(),
        },
        "pending": {
            "count": pending,
            "byKind": pending_by_kind,
            "oldestAt": oldest_pending,
            "scanned": pending_rows.len(),
        },
        "evidence": {
            "missing": missing_evidence,
            "inactive": inactive_evidence,
            "reusedSets": reused_evidence.len(),
            "items": evidence_samples,
        },
        "l2ByProject": l2_by_project,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evidence_filter_ignores_paths_and_external_references() {
        assert!(looks_like_memory_id("20261211123000_abcd"));
        assert!(!looks_like_memory_id("docs/a.md#abc123"));
        assert!(!looks_like_memory_id("run 47116808069"));
        assert!(!looks_like_memory_id("short"));
    }

    #[test]
    fn noise_report_is_conservative() {
        assert!(looks_like_noise("=== web_search 输出\n结果"));
        assert!(looks_like_noise("=== execute_bash 输出\n=== grep_search 输出"));
        assert!(!looks_like_noise("我们决定保留搜索缓存，并在下次构建前清理"));
    }

    #[test]
    fn cold_report_never_calls_mutation_api() {
        // 这个模块没有 write/update/delete/purge 依赖；用源码依赖清单锁住只读边界。
        let source = include_str!("governance.rs").split("#[cfg(test)]").next().unwrap_or("");
        for forbidden in ["write_inner(", "apply_update(", "delete_batch(", "set_valid_to("] {
            assert!(!source.contains(forbidden), "只读体检出现了写操作 {forbidden}");
        }
    }
}
