//! 技能仓库 · 挂载层（链接的建立 / 校验 / 摘除）。
//!
//! ── 挂载是什么 ──────────────────────────────────────────────
//! 在客户端技能目录里放一个**链接**，指向中央真身 `<hub>/skills/<name>`。
//! Windows 用 junction（目录联接，不需要管理员权限、能被资源管理器当目录用），
//! 其它平台用目录符号链接。客户端遍历技能目录时看到的是目录，读到的内容是
//! 中央那一份 —— 于是「改一处等于改全部」，而磁盘上只有一份内容。
//!
//! ── 三条底线，任何一条破都会伤到用户文件 ────────────────────
//! 1. **摘除只删链接本身**：绝不对链接目标递归删除。`remove_dir_all` 在链接上
//!    的行为各平台不一致，所以摘除只用 `remove_file`（符号链接）或
//!    `remove_dir`（junction —— Windows 上 junction 必须用这个）。
//! 2. **目标位置已有真实目录就报冲突**，绝不静默替换。那个目录里可能是用户
//!    改了一半的技能，替换掉等于把他的编辑扔了。
//! 3. **copy 模式只允许在内容一致时删除本地副本**。内容不同时删就是丢数据。
//!
//! ── 为什么校验要单独一个函数 ───────────────────────────────
//! 「台账说已挂载」与「磁盘上真的能进去」是两件事：真身被删、链接被系统清掉、
//! 用户手动改成了别的链接，都会让台账变得乐观。仪表盘的「失效挂载」和「一键
//! 修复」都读校验结果，不读台账。

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::scan;
use super::store;

/// 当前平台使用的链接类型名（落台账用）。
pub fn link_type() -> &'static str {
    if cfg!(windows) {
        "junction"
    } else {
        "symlink"
    }
}

/// 这个路径是不是链接（符号链接 / junction 都算）。
///
/// ── ⚠️ 这里曾经是整层挂载失效的根因（2026-12-12）────────────
/// 旧实现是「`file_type().is_symlink()` 或 `fs::read_link(path).is_ok()`」，
/// 注释还写着「Windows junction 在 std 里表现为 symlink_metadata + read_link
/// 成功」—— **那句是错的**。`std::fs::read_link` 的文档明写「path is not a
/// symbolic link」时返回错误，而 junction 是 **mount point 型重解析点**，
/// 不是符号链接，于是 `read_link` 对 junction 一律 `Err`。
///
/// 连锁后果（用户看到的就是这几条）：
/// 1. `make_link` 里 `mklink /J` 明明成功（exit 0），却被 `is_link` 判成没建成
///    → 降级「复制一份」，台账 `type` 记成 `copy`；
/// 2. 复制出来的是**真实目录**，下一轮扫描看到「工具版与中央一致」→ 又排一条
///    「改为共用」→ 再复制一份 → **永远修不完的死循环**；
/// 3. `verify` 判 `valid: false` → 仪表盘永远挂着「1 个失效挂载」；
/// 4. `repair` 走同一条 `mount` → 再复制一份 → **一键修复永远失败**；
/// 5. `unmount` 的 `if !is_link { return Err }` 直接拒绝摘除。
///
/// 正确判据是 **重解析点属性位** `FILE_ATTRIBUTE_REPARSE_POINT`（junction 与
/// 符号链接都带这一位），与 `config_migration.rs::is_link_like` 同一口径。
pub fn is_link(path: &Path) -> bool {
    let meta = match fs::symlink_metadata(path) {
        Ok(value) => value,
        Err(_) => return false,
    };
    is_link_meta(&meta)
}

/// 元数据是否是链接类目录项（符号链接 / Windows 重解析点）。
///
/// 与 `config_migration.rs::is_link_like` 同口径；那边服务于「遍历时别越界」，
/// 这边服务于「挂载是否已建立」，两处判据必须一致，否则一边认为挂了、
/// 另一边认为没挂。
///
/// `pub(crate)` 是给 `scan::is_link_entry` 用的 —— 扫描与挂载校验必须同源，
/// 各写一份就会重演 2026-12-12 那次「两处都错、还错得不一样」。
pub(super) fn is_link_meta(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        /// `FILE_ATTRIBUTE_REPARSE_POINT`。写死位值而不引 windows-sys 常量：
        /// 那个依赖只在 Windows 目标下存在，写死后本文件仍能跨平台编译。
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// 链接指向的目标（归一化后）。不是链接 / 读不出返回空串。
///
/// ── 为什么要分两条路 ────────────────────────────────────────
/// `fs::read_link` 只认**符号链接**；Windows junction 走它必然 `Err`（见
/// `is_link` 的说明）。junction 的目标只能从重解析点缓冲区里读，这里用
/// `fs::canonicalize` 拿它的最终落地路径 —— 对本模块的用途（「这条挂载是不是
/// 指向中央真身」）已经足够：canonicalize 会把 junction 解析到真实目录。
///
/// 代价是丢失「链接字面上写了什么」，但 `points_to` / `verify` 关心的都是
/// 「最终落在哪」，不是「字面写了哪」。符号链接仍优先走 `read_link`，保持
/// 原有语义（含相对路径链接）。
pub fn link_target(path: &Path) -> String {
    if let Ok(target) = fs::read_link(path) {
        return scan::normalize_link_target(&target);
    }
    // junction / mount point：read_link 读不出，退到规范路径。
    if is_link(path) {
        if let Ok(real) = fs::canonicalize(path) {
            return scan::normalize_link_target(&real);
        }
    }
    String::new()
}

/// 两个路径是否指向同一处。
///
/// ── 为什么不能只比字符串 ──────────────────────────────────
/// 把真身目录借到现成仓库（`skillsDir` → `.agent_skills/skills`）以后，同一个
/// 位置会有两种写法：`skills-hub/skills/x` 与 `.agent_skills/skills/x`，中间还
/// 可能隔一层 junction。只比字符串会把「本来就指向中央」的链接判成外链，于是
/// 明明挂着也显示未挂载。先 `canonicalize` 解析掉链接再比，才不会误判。
fn same_dir(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(left), Ok(right)) => scan::path_key(&left) == scan::path_key(&right),
        _ => false,
    }
}

/// 链接是否指向 `target`（忽略大小写与尾部斜杠差异，junction 先解析）。
pub fn points_to(path: &Path, target: &Path) -> bool {
    if same_dir(path, target) {
        return true;
    }
    let got = link_target(path);
    if got.is_empty() {
        return false;
    }
    scan::path_key(Path::new(&got)) == scan::path_key(target)
}

/// 建立挂载。返回 `{ action, linkPath, message? }`。
///
/// `action` 取值：`mounted` / `already` / `copied` / `conflict-real-dir` /
/// `conflict-diff-link` / `error`。调用方按它决定计数与提示。
pub fn mount(skill: &str, tool_dir: &Path, mode: &str, mount_name: &str) -> Value {
    let target = store::skills_dir().join(skill);
    let link_path = tool_dir.join(mount_name);
    if !target.is_dir() {
        return json!({
            "action": "error",
            "linkPath": link_path.to_string_lossy(),
            "message": format!("中央真身不存在：{}", target.display()),
        });
    }
    if !tool_dir.is_dir() {
        return json!({
            "action": "error",
            "linkPath": link_path.to_string_lossy(),
            "message": format!("工具目录不存在：{}", tool_dir.display()),
        });
    }

    if is_link(&link_path) {
        if points_to(&link_path, &target) && link_path.exists() {
            return json!({ "action": "already", "linkPath": link_path.to_string_lossy() });
        }
        return json!({
            "action": "conflict-diff-link",
            "linkPath": link_path.to_string_lossy(),
            "message": format!(
                "已有链接指向 {}，不是中央真身",
                link_target(&link_path)
            ),
        });
    }

    if link_path.exists() {
        if mode == "copy" {
            let local_hash = scan::tree_hash(&link_path);
            let central_hash = scan::tree_hash(&target);
            if !local_hash.is_empty() && local_hash == central_hash {
                // 内容一致：重建一份副本没有意义，直接算已挂载
                return json!({ "action": "already", "linkPath": link_path.to_string_lossy() });
            }
        }
        return json!({
            "action": "conflict-real-dir",
            "linkPath": link_path.to_string_lossy(),
            "message": "目标位置已有同名真实目录",
        });
    }

    if mode == "copy" {
        return match store::copy_dir_all(&target, &link_path) {
            Ok(()) => json!({
                "action": "copied",
                "type": "copy",
                "linkPath": link_path.to_string_lossy(),
            }),
            Err(message) => json!({
                "action": "error",
                "linkPath": link_path.to_string_lossy(),
                "message": message,
            }),
        };
    }

    match make_link(&target, &link_path) {
        Ok(()) => json!({
            "action": "mounted",
            "type": link_type(),
            "linkPath": link_path.to_string_lossy(),
        }),
        Err(message) => {
            // ── 链接建不了就退回复制 ────────────────────────────────
            // Windows 上建立目录符号链接需要「开发者模式」或管理员权限，
            // `std::os::windows::fs::symlink_dir` 走的是符号链接而不是 junction，
            // 权限不足时报 os error 1314。这时**不能直接失败**：用户的目录
            // 已经扫描过了，他只是想让技能可用。退回复制一份，并在结果里
            // 说清「为什么是副本」—— 否则下次同步看到真实目录又要冲突一轮。
            match store::copy_dir_all(&target, &link_path) {
                Ok(()) => json!({
                    "action": "copied",
                    "type": "copy",
                    "linkPath": link_path.to_string_lossy(),
                    "message": format!("{message}；已改为复制一份（副本模式）"),
                }),
                Err(copy_error) => json!({
                    "action": "error",
                    "linkPath": link_path.to_string_lossy(),
                    "message": format!("{message}；复制兜底也失败：{copy_error}"),
                }),
            }
        }
    }
}

/// 建立目录链接。
///
/// ── Windows 为什么不用 `symlink_dir` ────────────────────────
/// `std::os::windows::fs::symlink_dir` 建的是**符号链接**，需要「开发者模式」
/// 或管理员权限；未开这两样的机器上会报 os error 1314，于是每一个挂载都退回
/// 「复制一份」—— 那正好丢掉了本模块存在的理由（改一处等于改全部）。而
/// **junction 不需要任何特权**，所以改走 `mklink /J`：两者都是目录型重解析点，
/// 客户端看到的是目录、读到的内容是中央那一份，语义一致。
///
/// `mklink` 是 cmd 内建命令，路径会被 cmd 二次解析 —— 含 `& | < > ^ "` 时退回
/// 符号链接，绝不把用户路径拼进命令行。目标是 FAT/exFAT 卷（不支持重解析点）
/// 时 `mklink` 也会失败，同样退回符号链接，最后交给调用方的复制兜底。
#[cfg(unix)]
fn make_link(target: &Path, link_path: &Path) -> Result<(), String> {
    std::os::unix::fs::symlink(target, link_path)
        .map_err(|error| format!("建立符号链接失败 {}：{error}", link_path.display()))
}

#[cfg(windows)]
fn make_link(target: &Path, link_path: &Path) -> Result<(), String> {
    // ── 分隔符必须先统一成反斜杠（2026-12-13 报障的真根因）──────────
    // 台账里的路径是历史累积的，同一个渠道目录既有 `…\.workbuddy\skills`
    // 也有 `…\.workbuddy/skills`。`cmd` 只认反斜杠：参数里出现 `…\.workbuddy
    // /skills\wmpf` 时它把 `/skills` 当成**开关**，mklink 直接报「无效开关」
    // 退出 —— 于是一路退到 symlink_dir（没开发者模式则 1314）、再退到
    // copy_dir_all，工具目录里就留下一个真实副本，而不是快捷方式。
    //
    // 这就是「新收纳的那个技能图标跟别的不一样」的来源：那一条挂载的路径
    // 恰好是正斜杠拼出来的。Rust 的 fs API 两种都认，所以只有走 cmd 的这条
    // 路会炸 —— 归一化只作用于交给 cmd 的字符串。
    let link = link_path.to_string_lossy().replace('/', "\\");
    let dest = target.to_string_lossy().replace('/', "\\");
    // 用户名与客户端目录名不含 cmd 元字符，但「自定义目录」是用户手输的。
    let has_meta = |text: &str| {
        text.chars()
            .any(|c| matches!(c, '&' | '|' | '<' | '>' | '^' | '"' | '\n' | '\r'))
    };
    let fallback = |why: &str| {
        std::os::windows::fs::symlink_dir(target, link_path).map_err(|error| {
            format!("建立目录链接失败：{error}（{why}）")
        })
    };
    if has_meta(&link) || has_meta(&dest) {
        return fallback("路径含命令行元字符，未走 junction");
    }

    let output = match std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J", &link, &dest])
        .output()
    {
        Ok(value) => value,
        Err(error) => return fallback(&format!("调用 mklink 失败：{error}")),
    };
    // mklink 成功时退出码为 0；再验一次链接真的建出来了（mklink 有「已存在」
    // 等情形会返回 0 却什么都没做）。
    if output.status.success() && is_link(link_path) {
        return Ok(());
    }
    // ── 原路径正在消失时重试（2026-12-13 报障）─────────────────────
    // `do_mount` 是「先把真实目录 rename 进回收站、紧接着 mklink /J」。Windows
    // 上 rename 返回成功后目录项可能还没放干净，这一瞬间 mklink 报「已存在」，
    // 旧代码直接退到 symlink_dir（无开发者模式则 1314）→ 再退到 copy_dir_all，
    // 于是工具目录里留下一个**真实副本**：别的技能都是快捷方式，就它是个文件夹。
    // 这里不急着降级：路径已经不存在（= 只是删除收尾慢）时再试两次。
    if !link_path.exists() {
        for _ in 0..2 {
            std::thread::sleep(std::time::Duration::from_millis(80));
            let again = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J", &link, &dest])
                .output();
            if let Ok(value) = again {
                if value.status.success() && is_link(link_path) {
                    return Ok(());
                }
            }
        }
    }
    let detail = String::from_utf8_lossy(&output.stderr)
        .replace('\r', " ")
        .replace('\n', " ");
    let detail = detail.trim();
    fallback(if detail.is_empty() { "mklink 未成功" } else { &detail })
}

/// 摘除挂载：**只删链接本身**，绝不触碰目标。
pub fn unmount(link_path: &Path) -> Result<(), String> {
    if !is_link(link_path) {
        return Err("这个位置不是链接，拒绝摘除（真实目录请手动处理）".to_string());
    }
    // Windows junction 是「目录型重解析点」，`remove_file` 会失败（它不是文件），
    // `remove_dir` 才是正确动作；符号链接两种都可能成，先试 dir 再试 file。
    let as_dir = fs::remove_dir(link_path);
    if as_dir.is_ok() {
        return Ok(());
    }
    match fs::remove_file(link_path) {
        Ok(()) => Ok(()),
        Err(_) => {
            let first = as_dir.err().map(|error| error.to_string()).unwrap_or_default();
            Err(format!("摘除链接失败 {}：{first}", link_path.display()))
        }
    }
}

/// 校验一条挂载记录。
///
/// ── 为什么「指向别处的健康链接」不算失效 ────────────────────
/// 台账里可能残留别的中枢（AgentHub / WorkBuddy 自己的技能库）登记的挂载：
/// 链接存在、目标是个活着的技能目录，只是不指向本机中央真身。以前这种一律
/// 判「失效」，一键修复就会去摘掉它、重建成本程序中央的链接 —— 然后被那个
/// 中枢抢回去，用户看到的就是「点了全部重建、失效项还在」，两个软件在抢
/// 同一条路径。现在这种链接标 `external: true`：
/// `valid` 仍指「本程序的有效挂载」（不算 true），但失效统计与一键修复都会
/// 跳过它；要接管得在详情页 / 处理页显式解除登记。
pub fn verify(mount_record: &Value) -> Value {
    let path = PathBuf::from(mount_record.get("path").and_then(Value::as_str).unwrap_or(""));
    let skill = mount_record.get("name").and_then(Value::as_str).unwrap_or("");
    let central = store::skills_dir().join(skill);
    let link_exists = is_link(&path);
    let target = link_target(&path);
    let points_ok = same_dir(&path, &central)
        || (!target.is_empty() && scan::path_key(Path::new(&target)) == scan::path_key(&central));
    // 目标本身是个活技能目录（有 SKILL.md）。比较键不解析 `..`，所以不能用
    // `path_key(target) == path_key(central)` 判「指到中央」之后再谈外部 ——
    // 得先确认这条链接**没有**指到中央，再看目标是否健康。
    let target_is_live_skill = !target.is_empty()
        && Path::new(&target).join("SKILL.md").is_file();
    let external = link_exists && !points_ok && target_is_live_skill;

    // ── 复制模式的挂载是真实目录，不是链接（2026-12-12）───────────
    //
    // `is_link` 修好之后，junction 能被认出来了；但「复制模式」下挂载本来就
    // 是一个普通目录，`is_link` 永远是 false —— 若不单独判，复制模式的每一条
    // 挂载都会被算成「失效」，仪表盘常驻红点、一键修复每轮都重复制一遍。
    //
    // 判据三条同时成立才算有效副本：台账记的 `type` 是 `copy`、目录真的在、
    // 且内容与中央一致。内容不一致不算 —— 那是用户改过的副本，得人来决定。
    let recorded_copy = mount_record.get("type").and_then(Value::as_str) == Some("copy");
    let copy_ok = recorded_copy
        && !link_exists
        && path.is_dir()
        && central.is_dir()
        && {
            let left = scan::tree_hash(&path);
            !left.is_empty() && left == scan::tree_hash(&central)
        };

    let mut row = mount_record.clone();
    // `valid` 仍指「本程序的有效挂载」（链接指向中央真身，或内容一致的副本）。
    // 外链不算 valid，也不算失效 —— 用 `external` 单独标记，失效统计要排除它。
    row["valid"] = json!(((link_exists && points_ok) || copy_ok) && central.is_dir());
    row["external"] = json!(external);
    row["linkExists"] = json!(link_exists);
    row["pointsCentral"] = json!(points_ok || copy_ok);
    row["centralExists"] = json!(central.is_dir());
    row["copyMode"] = json!(copy_ok);
    row
}

/// 台账里所有挂载的实检结果（仪表盘 / 技能库的「失效挂载」都读它）。
///
/// `mode` 是配置里的挂载方式（`junction` / `copy`）：它决定「副本算不算有效
/// 挂载」。以前不看配置，于是「配置要链接、实际是副本」的挂载一律判 valid ——
/// 仪表盘显示「0 个失效」，`brokenMounts > 0` 才渲染的「一键修复」按钮根本
/// 不出现，用户没有任何入口把它改回快捷方式（2026-12-13 报障：
/// 「现在 .workbuddy/skills 文件夹中显示的就是真实目录」）。
pub fn verify_all(manifest: &Value, mode: &str) -> Vec<Value> {
    let mut rows: Vec<Value> = Vec::new();
    let census = link_census(manifest);
    let Some(skills) = manifest.get("skills").and_then(Value::as_object) else {
        return rows;
    };
    for (name, entry) in skills {
        let mounts = match entry.get("mounts").and_then(Value::as_array) {
            Some(list) => list,
            None => continue,
        };
        let central = store::skills_dir().join(name);
        for item in mounts {
            if !item.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
                continue;
            }
            let mut row = verify(item);
            let path = PathBuf::from(row.get("path").and_then(Value::as_str).unwrap_or(""));
            if is_stale_copy(&row, mode, &path, &central, &census) {
                // 与配置不符的副本：算失效，这样仪表盘会报出来、并露出
                // 「一键修复」——`repair` 里同一判据会把它重建为链接。
                row["valid"] = json!(false);
                row["staleCopy"] = json!(true);
            }
            row["skill"] = json!(name);
            rows.push(row);
        }
    }
    rows
}

/// 两个路径是否在同一卷上。
///
/// Windows 的 junction（`mklink /J`）**不能跨卷**：跨卷时只能建符号链接，而
/// 符号链接要开发者模式/管理员权限。所以「副本能不能改回快捷方式」得先看卷，
/// 否则每次巡检都会把它挪进回收站、再复制一份回来 —— 白折腾还留一堆垃圾。
fn same_volume(left: &Path, right: &Path) -> bool {
    if !cfg!(windows) {
        return true;
    }
    let root = |path: &Path| -> String {
        let text = path.to_string_lossy().replace('/', "\\").to_lowercase();
        match text.strip_prefix("\\\\") {
            // UNC：`\\server\share\...` 前两段才是卷名
            Some(rest) => {
                let mut parts = rest.splitn(3, '\\');
                let server = parts.next().unwrap_or("");
                let share = parts.next().unwrap_or("");
                format!("\\\\{server}\\{share}")
            }
            None => text.chars().take(2).collect(),
        }
    };
    let key = root(left);
    !key.is_empty() && key == root(right)
}

/// 目录分桶用的键。
///
/// `scan::path_key` 只做大小写归一，**不统一分隔符**。而台账里的路径是历史
/// 累积的，同一个渠道目录既有 `…\.workbuddy\skills` 也有 `…\.workbuddy/skills`
/// 两种写法（挂载时 `Path::join` 拼出来的、手工登记写进去的混在一起）。不统一
/// 就会把同一个渠道拆成两桶，`link_census` 数出来的链接/副本比例是错的，
/// 「副本是不是异类」也跟着判错。这里把反斜杠统一成正斜杠。
fn dir_key(path: &Path) -> String {
    scan::path_key(path).replace('\\', "/")
}

/// 每个工具目录里「链接 / 副本」各几条。
///
/// `repair` 用它判断一份副本是**异类**还是**常态**：同目录里多数是链接时，
/// 副本就是「当时没建成的链接」；整目录都是副本（`~/.workbuddy-ai` 那种）
/// 说明那个渠道本来就走复制模式，不该动它。
fn link_census(manifest: &Value) -> std::collections::HashMap<String, (usize, usize)> {
    let mut census: std::collections::HashMap<String, (usize, usize)> = std::collections::HashMap::new();
    let Some(skills) = manifest.get("skills").and_then(Value::as_object) else {
        return census;
    };
    for entry in skills.values() {
        let Some(mounts) = entry.get("mounts").and_then(Value::as_array) else {
            continue;
        };
        for item in mounts {
            let path = PathBuf::from(item.get("path").and_then(Value::as_str).unwrap_or(""));
            let Some(dir) = path.parent() else { continue };
            let slot = census.entry(dir_key(dir)).or_insert((0, 0));
            if is_link(&path) {
                slot.0 += 1;
            } else if path.is_dir() {
                slot.1 += 1;
            }
        }
    }
    census
}

/// 「配置要链接，实际却是副本」——判据只此一处，`verify_all` 与 `repair` 共用。
///
/// 四条同时成立：
///   ① `copyMode` 为真：台账记的是副本，且内容与中央一致（`verify` 已核哈希；
///      内容不一致的副本是用户改过的，绝不能动）；
///   ② `mode != "copy"`：配置要的是链接。用户明确选了复制模式就别管它；
///   ③ 同目录里链接比副本多：整目录都是副本的渠道（`~/.workbuddy-ai` 那种
///      108 条全 copy）是刻意复制，不是「没建成」；
///   ④ 同卷：junction 不能跨卷，跨卷改了也只会再复制一份回来。
fn is_stale_copy(
    row: &Value,
    mode: &str,
    path: &Path,
    central: &Path,
    census: &std::collections::HashMap<String, (usize, usize)>,
) -> bool {
    if mode == "copy" {
        return false;
    }
    if row.get("copyMode").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    if !same_volume(path, central) {
        return false;
    }
    let Some(dir) = path.parent() else {
        return false;
    };
    census
        .get(&dir_key(dir))
        .map(|(links, copies)| links > copies)
        .unwrap_or(false)
}

/// 一键修复：重建所有失效挂载，返回修好的条数。
///
/// 只处理「台账里有、链接丢了或指错」的情况。目标位置已有真实目录的不动 ——
/// 那是冲突，得人来裁决。
pub fn repair(manifest: &Value, mode: &str) -> Value {
    let mut repaired = 0usize;
    let mut failed: Vec<Value> = Vec::new();
    let Some(skills) = manifest.get("skills").and_then(Value::as_object) else {
        return json!({ "repaired": 0, "failed": failed });
    };
    // 每个工具目录里链接/副本的比例：副本只在「同目录多数是链接」时才算异类。
    let census = link_census(manifest);
    for (name, entry) in skills {
        let central = store::skills_dir().join(name);
        if !central.is_dir() {
            continue;
        }
        let Some(mounts) = entry.get("mounts").and_then(Value::as_array) else {
            continue;
        };
        for item in mounts {
            if !item.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
                continue;
            }
            let path = PathBuf::from(item.get("path").and_then(Value::as_str).unwrap_or(""));
            if path.as_os_str().is_empty() {
                continue;
            }
            let tool_dir = match path.parent() {
                Some(value) => value.to_path_buf(),
                None => continue,
            };
            let checked = verify(item);
            // ── 副本是不是「没建成的链接」（2026-12-13 报障）──────────────
            // 用户报的原话：「收纳完成后，workbuddy 里面的技能跟其他的不一样，
            // 其他的都是快捷方式样的图标，新添加的那个不是」。原因是
            // `do_mount` 先 rename 进回收站、紧接着 mklink 时路径还没消失干净，
            // 一路退回复制 —— 台账里留下一条 `type: "copy"`。
            //
            // 这种副本 `verify` 判 valid（内容一致），旧代码直接 `continue`，
            // 于是永远修不回来。判据见 `is_stale_copy`（与 `verify_all` 同一份，
            // 那边负责让仪表盘报出来并露出「一键修复」，这边负责真的重建）。
            let anomalous_copy = is_stale_copy(&checked, mode, &path, &central, &census);
            if checked.get("valid").and_then(Value::as_bool) == Some(true) && !anomalous_copy {
                continue;
            }
            // 外链是别的中枢在管的健康链接：摘了会被抢回去，两个软件抢同一条
            // 路径只会让「全部重建」永远修不完。不碰文件，提示用户去解除登记。
            if checked.get("external").and_then(Value::as_bool) == Some(true) {
                failed.push(json!({
                    "skill": name,
                    "tool": item.get("tool").cloned().unwrap_or(Value::Null),
                    "path": path.to_string_lossy(),
                    "message": "外部技能链接（其他中枢维护），未接管；可在处理页解除登记",
                }));
                continue;
            }
            let tool_dir = match path.parent() {
                Some(value) => value.to_path_buf(),
                None => continue,
            };
            if !tool_dir.is_dir() {
                failed.push(json!({
                    "skill": name,
                    "path": path.to_string_lossy(),
                    "message": "工具目录已不存在",
                }));
                continue;
            }
            // 指错的链接先摘掉（它不指向中央，留着也建不了新的）
            if is_link(&path) {
                let _ = unmount(&path);
            } else if path.exists() {
                if anomalous_copy {
                    // 副本挪进回收站再重建链接（`copyMode` 已核过内容哈希一致，
                    // 不会丢用户改动；回收站可恢复，比直接删安全）。
                    match store::to_trash(&path, name) {
                        Ok(_) => {
                            // 与 `plan::do_mount` 同一个坑：rename 返回后目录可能
                            // 还在消失中，这时 mklink 会报「已存在」→ 又退回副本。
                            for _ in 0..24 {
                                if !path.exists() {
                                    break;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(25));
                            }
                        }
                        Err(message) => {
                            failed.push(json!({
                                "skill": name,
                                "path": path.to_string_lossy(),
                                "message": format!("副本挪进回收站失败：{message}"),
                            }));
                            continue;
                        }
                    }
                } else {
                    failed.push(json!({
                        "skill": name,
                        "path": path.to_string_lossy(),
                        "message": "目标位置有真实目录，需人工裁决",
                    }));
                    continue;
                }
            }
            let mount_name = path
                .file_name()
                .map(|value| value.to_string_lossy().to_string())
                .unwrap_or_else(|| name.clone());
            let result = mount(name, &tool_dir, mode, &mount_name);
            let action = result.get("action").and_then(Value::as_str).unwrap_or("");
            // `copied` 只在「本来就要副本」时算修好；要把副本改成链接却仍然
            // 退回复制，等于没修 —— 如实报失败，别在仪表盘上抹平。
            if action == "mounted" || action == "already" || (action == "copied" && !anomalous_copy) {
                // 重建成功要把台账的 `type` 一起改掉：旧代码只建链接、不改记录，
                // 于是这条挂载会永远挂着 `copy` 这个过时标记 —— 而
                // 「异类副本」判据读的正是台账里的 `type`，下一轮又会把它当成
                // 待修项（用户会看到「修好了，但红点还在」）。
                if anomalous_copy {
                    let kind = result
                        .get("type")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .unwrap_or(link_type());
                    let tool_id = item.get("tool").and_then(Value::as_str).unwrap_or("");
                    if !tool_id.is_empty() {
                        let _ = store::set_mount(name, tool_id, &path, kind, true);
                    }
                }
                repaired += 1;
            } else {
                failed.push(json!({
                    "skill": name,
                    "path": path.to_string_lossy(),
                    "message": if action == "copied" {
                        "链接仍建不起来，又退回了副本（下次巡检会再试）".to_string()
                    } else {
                        result.get("message").and_then(Value::as_str).unwrap_or("修复失败").to_string()
                    },
                }));
            }
        }
    }
    json!({ "repaired": repaired, "failed": failed })
}