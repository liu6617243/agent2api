//! 技能仓库的「每日自动巡检」调度。
//!
//! ── 为什么必须有这个模块 ─────────────────────────────────
//! 参考实现（AgentHub）在配置页给了三个开关：每日自动检测、执行时刻、
//! 巡检自动修复与纳管。Agent2API 之前只有 HTTP 接口 `daily-check/run`，
//! **没有任何定时器** —— 也就是说那三个开关即使画出来也是装饰品，
//! 面板关掉就再也不会有第二次巡检。这里补的就是「没人点也要跑」那一半。
//!
//! ── 判据：从「上次该跑的时刻」推，不从 now 推 ──────────────
//! 用户设 09:00，如果他 10:00 才开机，那一次该跑的巡检不能静默丢掉：
//! 从 `lastRun`（或首次从「今天 09:00」）往后推，推出来的时刻一旦过去，
//! 下一个 tick 就立刻补跑。这与记忆调度 `memory::schedule` 的口径一致，
//! 那边已经踩过「从 now 推 → 静默跳过」的坑。
//!
//! ── 为什么用 60 秒 tick 而不是精确 sleep 到点 ───────────────
//! 睡到点要靠一次长 `sleep`，用户中途改时刻、关开关，那条 sleep 不会醒；
//! 60 秒轮询最坏晚一分钟，但每次都能看到最新配置。巡检本身是几十毫秒的
//! 磁盘 stat，一分钟一次的开销可以忽略。

// 生产代码也要构造 JSON（自动分发的结果），所以 `json!` 属于常态导入；
// 测试同样用它，无需再 `#[cfg(test)]` 重复引入一遍（会 E0252 重复导入）。
use serde_json::{json, Value};

use super::{invalidate, run_daily_check, tools};

/// 上一次自动巡检的时刻（epoch 毫秒），与手动巡检分开记。
///
/// 为什么不复用 `daily_check_status().checkedAt`：那个值是「最后一次巡检
/// 是什么时候」，手动点一次也会刷新它。拿它当自动调度的基准，会让「用户
/// 上午手动点了一下」变成「今晚这次自动巡检已经跑过了」，白等一天。
const LAST_AUTO_KEY: &str = "skillsHubDailyCheckAuto";

/// 轮询间隔：60 秒。最坏晚一分钟，换来「改配置立刻生效」。
const TICK_SECS: u64 = 60;

/// 读上次自动巡检时刻（没跑过给 `None`）。
fn last_auto_at() -> Option<i64> {
    crate::server::access::kv_get(LAST_AUTO_KEY)
        .and_then(|text| text.trim().parse::<i64>().ok())
        .filter(|value| *value > 0)
}

fn mark_auto_at(at: i64) {
    crate::server::access::kv_put(LAST_AUTO_KEY, &at.to_string());
}

/// `HH:MM` → `(hour, minute)`。与 `memory::schedule::parse_clock` 同一套规则，
/// 但那边是私有函数，这里保持「越界即 None」的语义自己实现一份，
/// 免得为了复用把记忆模块的内部函数提升成 pub。
fn parse_clock(text: &str) -> Option<(u32, u32)> {
    let (hour, minute) = text.trim().split_once(':')?;
    let hour: u32 = hour.trim().parse().ok()?;
    let minute: u32 = minute.trim().parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some((hour, minute))
}

/// 给配置收敛用：`HH:MM` 是否合法。`tools::load_config` 拿它判断
/// 「存进去的时刻能不能用」，坏值退回 09:00，避免调度器每分钟解析失败。
pub fn is_valid_clock(text: &str) -> bool {
    parse_clock(text).is_some()
}

/// `base` 之后（严格大于）的第一个「每天 HH:MM」本地时刻，epoch 毫秒。
///
/// 仅测试用（`next_daily_is_strictly_after` 验它不会原地打转）。
#[cfg(test)]
fn next_daily_after(base: i64, hour: u32, minute: u32) -> i64 {
    use chrono::{Local, NaiveTime, TimeZone};
    let moment = match Local.timestamp_millis_opt(base).single() {
        Some(value) => value,
        None => return base + 24 * 3600 * 1000,
    };
    let at = match NaiveTime::from_hms_opt(hour, minute, 0) {
        Some(value) => value,
        None => return base + 24 * 3600 * 1000,
    };
    let today = moment.date_naive();
    if let Some(today_at) = today
        .and_time(at)
        .and_local_timezone(Local)
        .single()
        .map(|value| value.timestamp_millis())
    {
        if today_at > base {
            return today_at;
        }
    }
    today
        .succ_opt()
        .unwrap_or(today)
        .and_time(at)
        .and_local_timezone(Local)
        .single()
        .map(|value| value.timestamp_millis())
        .unwrap_or(base + 24 * 3600 * 1000)
}

/// 「`now` 当天的 HH:MM」本地时刻，epoch 毫秒。
///
/// ── 为什么判定要按「今天这个点」而不是「上次之后的下一个点」──────
/// 用「上次之后的下一个点」判会出现两种错：
/// 1. 从没跑过（`last` 为空）时只能拿 `now - 25h` 当基准，推出来的是
///    **今天** 的 HH:MM，再对它推一次就变成明天 —— 开机晚于设定时刻
///    **永远补不上**，这正好是用户最需要的场景（白天开机、夜里关机）。
/// 2. 上次跑在三天前时，那个推法只往后推一天，仍然落在过去，
///    连续几个 tick 里反复补跑。
///
/// 改成「今天这个点到了没」：`now >= 今天 HH:MM` 且「上次自动巡检早于今天
/// 这个点」→ 跑一次。跨几天没开机也只补一次（不做 N 次补跑 —— 补跑三次
/// 巡检的价值是零，只会把日志刷满）。
///
/// 夏令时空档（`and_local_timezone` 回 Ambiguous/None）时退回 `now`，
/// 效果是「这一轮不跑、下一分钟再看」，宁可晚一分钟也不要算错日期。
fn today_at(now: i64, hour: u32, minute: u32) -> i64 {
    use chrono::{Local, NaiveTime, TimeZone};
    let moment = match Local.timestamp_millis_opt(now).single() {
        Some(value) => value,
        None => return now,
    };
    let at = match NaiveTime::from_hms_opt(hour, minute, 0) {
        Some(value) => value,
        None => return now,
    };
    moment
        .date_naive()
        .and_time(at)
        .and_local_timezone(Local)
        .single()
        .map(|value| value.timestamp_millis())
        .unwrap_or(now)
}

/// 判定「现在该不该跑」，纯函数（不读 kv、不碰磁盘），便于单测。
///
/// 把 `last` 作为参数传入而不是内部读 kv：测试才能构造「从没跑过」与
/// 「今天已经跑过」两种现场。
pub fn decide(schedule: Option<&Value>, now: i64, last: Option<i64>) -> bool {
    let enabled = schedule
        .and_then(|value| value.get("dailyCheck"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !enabled {
        return false;
    }
    let time_text = schedule
        .and_then(|value| value.get("dailyCheckTime"))
        .and_then(Value::as_str)
        .unwrap_or("09:00");
    let (hour, minute) = parse_clock(time_text).unwrap_or((9, 0));

    // 判定：今天这个点到了没 + 上次自动巡检是否早于今天这个点。
    //
    // 这两个条件合起来天然幂等：跑过一次后 `last` 变成「今天这个点之后」，
    // 同一天内后续 tick 一律不再触发；跨几天没开机，只补跑今天这一次。
    let due = today_at(now, hour, minute);
    if now < due {
        return false;
    }
    if let Some(previous) = last {
        if previous >= due {
            return false;
        }
    }
    true
}

/// 一次 tick 的判定：该跑就跑，返回 `Some(结果)`；不该跑给 `None`。
pub fn tick_once(config: &Value, now: i64) -> Option<Value> {
    let schedule = config.get("schedule");
    if !decide(schedule, now, last_auto_at()) {
        return None;
    }

    let auto_mount = schedule
        .and_then(|value| value.get("dailyCheckAutoMount"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let result = run_daily_check(auto_mount);
    mark_auto_at(now);
    Some(result)
}

/// 起调度线程。重复调用只跑一轮（桌面壳重启后端时 `start` 可能被再次调用）。
pub fn spawn() {
    use std::sync::atomic::{AtomicBool, Ordering};

    static STARTED: AtomicBool = AtomicBool::new(false);
    // 用 `Once` 语义：第二次调用直接返回，不叠加第二条轮询线程。
    // 这里刻意不用 `swap` 后提前 return 的写法 —— 下面 `spawn_task` 是异步的，
    // 必须在同步阶段就决定「要不要起」，否则两条线程同时进 loop。
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }

    // 这条线程没有停止条件：后端进程活着它就该在跑，进程退出线程随之消失。
    // 不做「可以外部关掉」的开关 —— 那是配置里 `schedule.dailyCheck` 的职责，
    // 在循环里每轮重读即可，不需要再引一层生命周期管理。
    crate::spawn_task(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(TICK_SECS));
        loop {
            ticker.tick().await;
            // 每轮重读配置：用户在面板上改时刻 / 关开关，下一分钟就生效，
            // 不需要重启后端。
            let config = tools::load_config();
            let now = crate::server::logging::now_ms();
            if let Some(result) = tick_once(&config, now) {
                invalidate();
                // 不额外写一条 `task_run` 台账：巡检结论本身就落在
                // `skillsHubDailyCheck` 里，配置页会直接读它展示状态条。
                // 再造一份台账只会让「自动化」页出现一堆没人点的记录。
                let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let summary = result
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                crate::server::logging::log(
                    "[SkillsHub]",
                    &format!(
                        "每日自动巡检完成（{}）：{summary}",
                        if ok { "健康" } else { "有待处理" }
                    ),
                );
            }
        }
    });
}

// ── 自动分发：AgentHub 的 watch 模式 ─────────────────────────

/// 一次自动分发的判定与执行。
///
/// ── 它补的是哪道缺口 ────────────────────────────────────────
/// AgentHub 有 `watch.cjs`：15 秒快照各渠道目录（连续两拍一致才动），零冲突就
/// 自动 `executeSync`（收纳 + 挂载），有冲突只提醒。它的触发源是**渠道目录变化**。
/// 而 WebDAV 把技能拉进中央库**不会改任何渠道目录** —— 所以换了新电脑、同步完
/// 一百个技能，两家的 watch 都不会启动。Agent2API 这边更差一步：同步包原先连
/// 台账都不带，技能全部落进「中央未登记」。
///
/// 台账进包（`sync_modules`）解决了「列表里看不见」；这个线程解决「看得见但
/// 没挂上」。判据是「中央库里有目录、台账里没登记」—— 那是**明确需要动作**的
/// 状态，且 `adopt_all` + `execute` 都是幂等的，重复跑不会产生副作用。
///
/// ── 为什么带着 30 秒静默期 ─────────────────────────────────
/// 同步是分几步完成的（下行 → 落盘 → 上行），中间任何一刻去看都会看到「一半
/// 的技能已落地」。若那时就分发，会把第一批挂上、第二批留到下一拍 —— 用户看到
/// 的是「挂载数一会儿一个变」。所以要求「连续两拍（≈ 30 秒）都没有新增未登记」
/// 才动手，与 AgentHub「快照连续两拍稳定」同一条理由。
fn auto_dispatch_tick(config: &Value, now: i64) -> Option<Value> {
    let schedule = config.get("schedule");
    let enabled = schedule
        .and_then(|value| value.get("autoDispatch"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !enabled {
        clear_pending();
        // 关掉时把冷却记录也清掉：用户关一轮再开，是明确要求「重新开始看」。
        // 不清的话，重新打开后前 10 分钟对同一批完全静默 —— 那看起来像功能坏了。
        crate::server::access::kv_put(STUCK_KEY, "");
        return None;
    }

    // 未登记数：中央库有目录、台账没记为 0 → 无需动作。
    //
    // 只读 `plan` 的规划结果不走 `overview()`：后者还要算渠道矩阵、挂载健康、
    // 报告列表，而这条线程 15 秒一次。`pending_hub_extra()` 是同一份 `hub_extra`
    // 的轻量入口（见 `plan::hub_extra`）。
    let pending = super::pending_hub_extra();
    if pending.is_empty() {
        clear_pending();
        // 未登记集合空了 = 那批「纳管不动」的技能已经不在中央库了（用户删了、
        // 或改成真身又被收走了）。冷却记录随之作废：留着它只会在之后某批
        // 恰好签名相同时把检查挡住，而那批与本批毫无关系。
        crate::server::access::kv_put(STUCK_KEY, "");
        return None;
    }

    // 连续两拍同一批才算稳定：`pending_sig` 记上一拍的「名字集合 + 计数」。
    let sig = format!("{}:{}", pending.len(), pending.join("\u{1}"));
    // 这一批刚试过、一个都没纳管成功，且还没过冷却期 → 不上手。判据放在稳定
    // 判定之前：冷却期内连「记签名」都不必做，否则每拍都要写一次 kv。
    if in_stuck_cooldown(now, &sig) {
        return None;
    }
    let previous = crate::server::access::kv_get(PENDING_KEY);
    if previous.as_deref() != Some(sig.as_str()) {
        crate::server::access::kv_put(PENDING_KEY, &sig);
        return None;
    }

    // 稳定了 —— 纳管 + 分发。有冲突时 `execute` 自己不落挂载，只记冲突，
    // 与 AgentHub「有冲突绝不替人裁决」一致。
    //
    // ── 为什么「纳管 0 个」要记一次冷却 ────────────────────────
    // 判据是「中央库有目录、台账没登记」。纳管全失败时（所有未登记项都是链接、
    // 或者同名目录里没有 SKILL.md）这个判据下一拍**仍然成立**，签名一模一样 →
    // 又是「连续两拍稳定」→ 再纳管一遍。这条线程 15 秒一拍，等于每 15 秒扫一遍
    // 中央目录并尝试写台账，永远不停。用户看不到任何变化，日志却会刷满。
    //
    // 所以：一条都没纳管成功 = 这批是「纳管也解决不了」的，记下签名与时刻，
    // 冷却期（10 分钟）内不再对同一批重试。签名变了（用户真放了新技能进来、
    // 或把那几个链接改成了真身）就立刻恢复。
    let adopted_count = match super::adopt_all_skills().get("adopted").and_then(Value::as_u64) {
        Some(count) => count,
        None => 0,
    };
    if adopted_count == 0 {
        crate::server::access::kv_put(STUCK_KEY, &format!("{now}\u{1}{sig}"));
        crate::server::access::kv_put(PENDING_KEY, "");
        return Some(json!({
            "at": now,
            "pending": pending.len(),
            "adopted": 0,
            "stuck": true,
            "dispatched": json!({}),
            "conflicts": 0,
        }));
    }
    let dispatched = super::sync_now(super::plan::Scope::All);
    crate::server::access::kv_put(PENDING_KEY, "");
    // 这一批已经办掉了 → 上次留的「困境记录」必须清掉。否则下一批如果恰好
    // 签名撞上（同名同数的一批反复出现），会莫名其妙被旧冷却挡住。
    crate::server::access::kv_put(STUCK_KEY, "");
    Some(json!({
        "at": now,
        "pending": pending.len(),
        "adopted": adopted_count,
        "stuck": false,
        "dispatched": dispatched.get("summary").cloned().unwrap_or(json!({})),
        "conflicts": dispatched.get("conflicts").cloned().unwrap_or(json!(0)),
    }))
}

/// 上一拍看到的未登记技能集合。存 kv 而不是内存：桌面壳重启后端后，
/// 「连续两拍」不能因为进程重启就当成第一次（那会让一次重启把半份结果分发出去）。
const PENDING_KEY: &str = "skillsHubAutoDispatchPending";

/// 「纳管不动」的那一批：`<时刻>\u{1}<签名>`。冷却期见 `STUCK_COOLDOWN_MS`。
const STUCK_KEY: &str = "skillsHubAutoDispatchStuck";

/// 纳管 0 个之后的冷却时长。取 10 分钟：短到用户手动改完文件不用等太久，
/// 长到不会变成每个 15 秒一拍的空转。
const STUCK_COOLDOWN_MS: i64 = 10 * 60 * 1000;

/// 这一批是不是刚试过、还没过冷却期。
fn in_stuck_cooldown(now: i64, sig: &str) -> bool {
    match crate::server::access::kv_get(STUCK_KEY) {
        Some(text) => stuck_cooling(&text, now, sig),
        None => false,
    }
}

/// 纯判定：`stored` 是 `STUCK_KEY` 里的原文。抽出来是为了能单测 —— 直接测
/// `in_stuck_cooldown` 要建一个真 sqlite。
fn stuck_cooling(stored: &str, now: i64, sig: &str) -> bool {
    let mut parts = stored.splitn(2, '\u{1}');
    let at = parts
        .next()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(0);
    let saved = parts.next().unwrap_or("");
    // 签名不同 = 那批已经变了（用户换了内容 / 放了新技能），立刻恢复检查
    saved == sig && now.saturating_sub(at) < STUCK_COOLDOWN_MS
}

fn clear_pending() {
    // 只在确实留着上一拍签名时才写。这条线程 15 秒一拍，而「没有未登记技能」
    // 是绝大多数时候的状态 —— 无条件 `kv_put("")` 会变成一条定时写 sqlite 的
    // 空转，每拍一次事务、且永远写同样的值。
    match crate::server::access::kv_get(PENDING_KEY) {
        Some(text) if !text.is_empty() => crate::server::access::kv_put(PENDING_KEY, ""),
        _ => {}
    }
}

/// 起自动分发线程。与 `spawn` 同一条「重复调用只跑一轮」纪律。
pub fn spawn_dispatch() {
    use std::sync::atomic::{AtomicBool, Ordering};

    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }

    crate::spawn_task(async move {
        // 固定 15 秒一拍：配置里的 `autoDispatchInterval` 是**判定间隔**，
        // 轮询本身固定 15 秒，这样改配置最多 15 秒生效，不用重建定时器。
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(15));
        loop {
            ticker.tick().await;
            let config = tools::load_config();
            let interval = config
                .get("schedule")
                .and_then(|value| value.get("autoDispatchInterval"))
                .and_then(Value::as_i64)
                .unwrap_or(15)
                .clamp(5, 600);
            if interval > 15 {
                // 用户把间隔调大：跳过中间几拍，等价于「每 interval 秒看一次」。
                // 用 ticks 计数而不是另起定时器 —— 少一条生命周期要管。
                let now = crate::server::logging::now_ms();
                let last = crate::server::access::kv_get(LAST_DISPATCH_KEY)
                    .and_then(|text| text.trim().parse::<i64>().ok())
                    .unwrap_or(0);
                if now - last < interval * 1000 {
                    continue;
                }
                crate::server::access::kv_put(LAST_DISPATCH_KEY, &now.to_string());
            }
            let now = crate::server::logging::now_ms();
            if let Some(result) = auto_dispatch_tick(&config, now) {
                invalidate();
                let pending = result.get("pending").and_then(Value::as_u64).unwrap_or(0);
                let adopted = result.get("adopted").and_then(Value::as_u64).unwrap_or(0);
                let conflicts = result.get("conflicts").and_then(Value::as_u64).unwrap_or(0);
                let stuck = result.get("stuck").and_then(Value::as_bool).unwrap_or(false);
                // 纳管 0 个时不能报「自动分发完成」—— 什么都没发生，日志里写
                // 「完成」会让人以为那批技能已经在各渠道里了。这里明说这一批
                // 纳管不了、进冷却，需要人看（多半是链接或目录缺 SKILL.md）。
                if stuck {
                    crate::server::logging::log(
                        "[SkillsHub]",
                        &format!(
                            "自动分发跳过：未登记 {pending} 个，纳管 0 个（这批不是可纳管的真身目录），10 分钟内不再重试"
                        ),
                    );
                    continue;
                }
                crate::server::logging::log(
                    "[SkillsHub]",
                    &format!(
                        "自动分发完成：未登记 {pending} 个 → 纳管 {adopted} 个，冲突 {conflicts} 条{}",
                        if conflicts > 0 { "（冲突需人工裁决，未自动覆盖）" } else { "" }
                    ),
                );
            }
        }
    });
}

/// 上一次真正执行自动分发检查的时刻（间隔调大时用）。
const LAST_DISPATCH_KEY: &str = "skillsHubAutoDispatchAt";

#[cfg(test)]
mod tests {
    use super::*;

    /// 开关关掉时，任何时刻都不该跑。
    #[test]
    fn disabled_never_runs() {
        let config = json!({ "schedule": { "dailyCheck": false, "dailyCheckTime": "00:00" } });
        assert!(!decide(config.get("schedule"), 1_700_000_000_000, None));
    }

    /// 今天这个点还没到 → 不跑。
    #[test]
    fn not_due_yet() {
        use chrono::{Local, TimeZone};
        let today = Local::now().date_naive();
        let at_0800 = Local
            .from_local_datetime(&today.and_hms_opt(8, 0, 0).unwrap())
            .single()
            .unwrap()
            .timestamp_millis();
        let config = json!({ "schedule": { "dailyCheck": true, "dailyCheckTime": "09:00" } });
        assert!(
            !decide(config.get("schedule"), at_0800, None),
            "08:00 时 09:00 那次还没到，不该跑"
        );
    }

    /// 今天这个点已过、从没跑过 → 跑（白天开机补跑昨夜/今早那次）。
    #[test]
    fn due_and_never_ran() {
        use chrono::{Local, TimeZone};
        let today = Local::now().date_naive();
        let at_1000 = Local
            .from_local_datetime(&today.and_hms_opt(10, 0, 0).unwrap())
            .single()
            .unwrap()
            .timestamp_millis();
        let config = json!({ "schedule": { "dailyCheck": true, "dailyCheckTime": "09:00" } });
        assert!(
            decide(config.get("schedule"), at_1000, None),
            "10:00 时 09:00 已过且从没跑过，必须补跑"
        );
    }

    /// 今天这个点已过，但今天已经跑过 → 不重复跑（幂等）。
    #[test]
    fn due_but_already_ran_today() {
        use chrono::{Local, TimeZone};
        let today = Local::now().date_naive();
        let at_0930 = Local
            .from_local_datetime(&today.and_hms_opt(9, 30, 0).unwrap())
            .single()
            .unwrap()
            .timestamp_millis();
        let at_1000 = at_0930 + 30 * 60 * 1000;
        let config = json!({ "schedule": { "dailyCheck": true, "dailyCheckTime": "09:00" } });
        assert!(
            !decide(config.get("schedule"), at_1000, Some(at_0930)),
            "09:30 已经跑过，10:00 不该再跑一次"
        );
    }

    /// `HH:MM` 解析：合法值正常，越界给 None。
    #[test]
    fn clock_parsing() {
        assert_eq!(parse_clock("09:00"), Some((9, 0)));
        assert_eq!(parse_clock(" 23:59 "), Some((23, 59)));
        assert_eq!(parse_clock("24:00"), None);
        assert_eq!(parse_clock("9:70"), None);
        assert_eq!(parse_clock("abc"), None);
    }

    /// 从基准往后推的时刻一定严格大于基准（不会原地打转）。
    #[test]
    fn next_daily_is_strictly_after() {
        let base = 1_700_000_000_000;
        let next = next_daily_after(base, 9, 0);
        assert!(next > base, "推出来的时刻必须晚于基准，否则会死循环");
        let again = next_daily_after(next, 9, 0);
        assert!(again > next, "连续两次推必须是不同天的时刻");
    }

    /// `today_at` 必须落在「与 now 同一天」的 HH:MM 上。
    #[test]
    fn today_at_is_same_day() {
        use chrono::{Local, TimeZone};
        let now = 1_700_000_000_000;
        let at = today_at(now, 9, 0);
        let now_dt = Local.timestamp_millis_opt(now).unwrap();
        let at_dt = Local.timestamp_millis_opt(at).unwrap();
        assert_eq!(
            now_dt.date_naive(),
            at_dt.date_naive(),
            "today_at 不能漂到别的日期"
        );
        assert_eq!(at_dt.format("%H:%M").to_string(), "09:00");
    }

    // ── 自动分发的「纳管不动」冷却 ──────────────────────────────
    //
    // 这一组守的是「纳管 0 个时不能每 15 秒重试一遍」：判据（中央有目录、台账
    // 没登记）在一批纳管不动的技能上**永久成立**，没有冷却就是一条永不停止的
    // 空转线程。三条断言分别对「冷却内」「冷却外」「签名变了」三个分支。

    fn stuck_text(at: i64, sig: &str) -> String {
        format!("{at}\u{1}{sig}")
    }

    /// 同一批、10 分钟内 → 冷却中，不重试。
    #[test]
    fn stuck_within_cooldown() {
        let sig = "3:a\u{1}b\u{1}c";
        let at = 1_700_000_000_000;
        assert!(
            stuck_cooling(&stuck_text(at, sig), at + 60_000, sig),
            "1 分钟后还在冷却期，必须跳过"
        );
        assert!(
            stuck_cooling(&stuck_text(at, sig), at + STUCK_COOLDOWN_MS - 1, sig),
            "冷却期最后一毫秒仍在冷却"
        );
    }

    /// 同一批、冷却期满 → 恢复重试（用户可能已经修好了）。
    #[test]
    fn stuck_cooldown_expires() {
        let sig = "3:a\u{1}b\u{1}c";
        let at = 1_700_000_000_000;
        assert!(
            !stuck_cooling(&stuck_text(at, sig), at + STUCK_COOLDOWN_MS, sig),
            "冷却期满必须允许再试一次"
        );
    }

    /// 签名变了 → 立刻恢复，哪怕只过了 1 秒。否则用户放了新技能进来要白等
    /// 10 分钟才被发现。
    #[test]
    fn stuck_signature_change_resets() {
        let at = 1_700_000_000_000;
        let stored = stuck_text(at, "3:a\u{1}b\u{1}c");
        assert!(
            !stuck_cooling(&stored, at + 1_000, "4:a\u{1}b\u{1}c\u{1}d"),
            "集合变了就是新的一批，不能被旧冷却挡住"
        );
    }

    /// 时钟回拨（`now < at`）不能把冷却期算成负数而永久拦住。
    #[test]
    fn stuck_clock_rewind_does_not_lock() {
        let sig = "1:x";
        let at = 1_700_000_000_000;
        // saturating_sub → 0，0 < 冷却时长 → 仍在冷却；关键是**不能 panic**，
        // 也不能因为负数比较得出「永远在冷却」以外的怪结果。
        assert!(stuck_cooling(&stuck_text(at, sig), at - 5_000, sig));
    }

    /// 空值 / 脏值不该被当成「有冷却」—— 否则一次写坏会让功能永久失效。
    #[test]
    fn stuck_garbage_is_not_cooling() {
        assert!(!stuck_cooling("", 1_700_000_000_000, "1:x"));
        assert!(!stuck_cooling("not-a-number\u{1}1:x", 1_700_000_000_000, "1:x"));
    }
}