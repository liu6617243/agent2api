//! 订阅内核（mihomo sidecar）：按需下载、配置生成、进程管理、节点同步。
//!
//! ── 为什么单独一个模块（对照 Clash Verge Rev 的 sidecar 形态）──
//! 订阅节点是 ss / vmess / vless / trojan / hysteria2 这类协议，出网层
//! （`core::egress`）只认 http / socks5 —— 内核负责把订阅转换成本地
//! http/socks 监听器（每节点一个端口），出网层照旧连 `127.0.0.1:端口`，
//! 协议代码一行不改。内核本体是 mihomo 官方二进制（GPL-3.0，按需下载、
//! sha256 校验后落 `kernel_dir()` —— 默认 `{config_dir}/proxy-kernel/`，
//! 下载弹窗里能改到别的盘上），与本进程是**两个独立程序**（通过本地 socket
//! 通信，GPL 的「聚合」语义，本项目保持 MIT）。
//!
//! ── 下载按需而不是捆绑 ───────────────────────────────────────
//! 内核 ~20-40MB/平台，捆绑进安装包会让所有用户（多数不用订阅功能）白背
//! 这份体积；按需下载在「订阅管理」第一次点「下载内核」时才拉（GitHub
//! Release 的预编译产物）。出口与目录都由**下载弹窗**在开始前定下并落配置：
//! 出口是选定的那条线路（没选时走直连 → Clash 混合端口兜底的默认链），
//! 目录是 `kernelDir`；sha256 与 pin 死的值对不上就整体拒装。
//!
//! ── 单 worker 串行（为什么不并发 spawn / kill）────────────────
//! 内核操作（下载 / 重建配置 / 重启 / 刷新）互相踩：并发重启会 spawn 出两个
//! 内核抢同一批端口，并发下载与重启会互相看到半截状态。所有命令进一条
//! mpsc 队列、一个 worker 串行消费；API handler 只投命令 + 读快照，界面用
//! 轮询看进度（下载字节 / 运行状态），不引入第二条推送通道。
//!
//! ── 与代理池的关系 ──────────────────────────────────────────
//! 内核拉到订阅后把节点镜像进池（`proxy_pool::sync_subscription_nodes`，
//! `source: "subscription"` 的只读条目，账号按 id 引用）；订阅删了 / 节点
//! 消失了，镜像条目随之摘掉 —— 与 Clash Verge 镜像（`proxy_pool::sync_clash`）
//! 同一套只读语义。端口映射（节点 → 本地端口）持久在内核目录的
//! `kernel-state.json` 里：重启后端口保持稳定，账号引用不会因重启漂移。

use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use crate::server::core::account_store::AccountStore;
use crate::server::core::{proxy_pool, proxy_settings};
use crate::server::logging;

pub mod assets;
pub mod download;
pub mod import;
pub mod layout;
pub mod runtime;
pub mod zip;

/// 镜像线路白名单（镜像前缀只在 `download` 里定义一份，API 层校验时复用）
pub use download::{is_known_mirror, MIRROR_PREFIXES};

/// 内核的**基线**版本（兜底用；真正生效的版本见 [`assets::current`]）。
///
/// ── 2026-12-15 语义变更：从「pin 死」改成「基线」─────────────────
/// 原来这里是唯一的版本来源，改一次要同步 `assets.rs` 里 **12 份 sha256**
/// （六个平台 × 压缩包/二进制各一把）。用户的诉求是「mihomo 更新了，
/// 你这里还是 v1.19.34」—— 版本跟着我们发版走，官方新特性永远慢一拍。
///
/// 现在改成：**启动时查一次上游最新 release**（`assets::refresh`），查到就用
/// 上游的版本号与 asset digest；查不到（国内直连 api.github.com 常失败）就
/// 退回这里的基线。两条路都保证「能装、能校验」，区别只是版本新旧。
///
/// 本常量因此只承担两件事：
///   1. 没有任何网络时的兜底版本；
///   2. 旧布局迁移（`layout::legacy_install`）时给那个「无版本标记的 exe」
///      安一个保守的名字 —— 记成基线，界面就会提示可更新，用户点一次即对齐。
/// **加新版本不再需要改这里** —— 上游发版后本程序自己就能看到。
pub const KERNEL_VERSION: &str = assets::BASELINE_VERSION;

/// 当前生效的版本号：上游查到就用上游的，否则退回基线。
///
/// ── 与 `KERNEL_VERSION` 的分工 ──────────────────────────────
/// `KERNEL_VERSION` 是**兜底常量**，`current_version()` 是**运行期答案**。
/// 界面上的「可更新到 X」判断的是「磁盘上实际装的版本」（
/// `layout::installed_version`）与 `current_version()` 的先后关系 ——
/// 所以这里必须返回真正可安装的最新版，写死就会让用户永远看不到更新提示。
pub fn current_version() -> String {
    assets::current()
        .map(|release| release.version)
        .unwrap_or_else(|| KERNEL_VERSION.to_string())
}

/// 上游版本查询的节流窗口（**还没查到过**时）。
///
/// 状态接口被界面每秒轮询一次，如果没有节流，每次轮询都会打一次
/// `api.github.com` —— 匿名限额 60 次/小时，几十秒就打光，之后连正常查询
/// 都会被 403 挡掉。十分钟一次足够：内核发版以天为单位。
const REFRESH_INTERVAL_MS: u64 = 10 * 60 * 1000;

/// 已查到之后的复查窗口（**更长**）。
///
/// 桌面端常常开着好几天，只在启动时查一次会让「上游发版」永远发现不到。
/// 但也不能按十分钟查 —— 那就白烧限额了。六小时一次：发版以天为单位，
/// 半天内一定跟上，日常开销可以忽略。用户想立刻看到，用「检查更新」。
const REFRESH_RECHECK_MS: u64 = 6 * 60 * 60 * 1000;

/// 上次尝试查询上游的时刻（毫秒时间戳；0 = 还没查过）
static LAST_REFRESH_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// 上一次自动查询是否还在飞（防并发重复请求）
static REFRESHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 占住 `REFRESHING` 的守卫：**Drop 里清**。
///
/// 为什么不用「查完手动 store(false)」：`refresh()` 里有一堆 `?`、reqwest 与
/// serde 的路径，任何一条 panic 都会让手动那次 store 跑不到 —— 于是标志永远为
/// true，此后再也查不到上游版本（表现是「永远显示内置版本，点检查更新也没反应」，
/// 而且完全没有报错）。Drop 在展开（unwind）时照样执行，这个坑就堵住了。
struct RefreshGuard;

impl Drop for RefreshGuard {
    fn drop(&mut self) {
        REFRESHING.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// 抢 `REFRESHING`：抢到返回守卫，没抢到返回 None。
fn acquire_refresh() -> Option<RefreshGuard> {
    if REFRESHING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        None
    } else {
        Some(RefreshGuard)
    }
}

/// 触发一次上游版本查询（后台跑，失败静默 —— 基线兜底）。
///
/// 调用点有三处：`spawn_worker`（进程启动）、状态接口（界面打开订阅页时）、
/// 手动「检查更新」（[`force_refresh`]）。节流见上面两个窗口常量，重复调用安全。
pub fn kick_refresh() {
    let now = crate::server::logging::now_ms();
    // 查到过就用更长的复查窗口（六小时），没查到过用短窗口（十分钟重试）——
    // 「一次失败就再也不试」会让开机无网的机器永远停在基线版本
    let window = if assets::upstream_known() {
        REFRESH_RECHECK_MS as i64
    } else {
        REFRESH_INTERVAL_MS as i64
    };
    let last = LAST_REFRESH_MS.load(std::sync::atomic::Ordering::SeqCst);
    if last != 0 && now.saturating_sub(last) < window {
        return;
    }
    // 节流窗口是秒级的，挡不住「同一毫秒里两个请求同时进来」——再抢一次标志兜底，
    // 否则首屏几个并发请求会各打一次 GitHub API
    let Some(guard) = acquire_refresh() else { return };
    LAST_REFRESH_MS.store(now, std::sync::atomic::Ordering::SeqCst);
    spawn_refresh_task(guard);
}

/// 强制重新查询上游（手动「检查更新」按钮）：无视节流与既有结果，**同步等结果**。
///
/// 与 [`kick_refresh`] 分开是因为两者的语义不同：节流面的是**自动**查询
/// （省匿名限额），用户主动点的那次不该被「十分钟前查过了」挡掉 —— 否则用户
/// 明明看到官方发版了、点一下还是旧版本号，会以为功能坏了。
///
/// 返回值直接来自网络请求，所以调用方（API handler）能立刻告诉用户成没成。
pub async fn force_refresh() -> Result<assets::Release, String> {
    use std::sync::atomic::Ordering as AtomicOrdering;
    // 手动查询也要占住同一把锁：自动查询正在飞时不再叠一条（两条同样的请求
    // 只白烧一次限额）。占不到就等自动那次收尾，然后直接汇报它的结果。
    let Some(_guard) = acquire_refresh() else {
        for _ in 0..80 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if !REFRESHING.load(AtomicOrdering::SeqCst) {
                break;
            }
        }
        // 等完了：查到上游就报成功，否则把那次失败的原因原样交出去
        return match assets::current() {
            Some(release) if release.from_upstream => Ok(release),
            _ => Err(assets::refresh_error().unwrap_or_else(|| "上一次查询还没有结果".to_string())),
        };
    };
    LAST_REFRESH_MS.store(crate::server::logging::now_ms(), AtomicOrdering::SeqCst);
    // `_guard` 在 return 时 drop，把 REFRESHING 清掉（panic 时也一样）
    assets::refresh().await
}

/// 真正发起那次网络请求（`kick_refresh` 用；`guard` 随任务结束 drop）。
fn spawn_refresh_task(guard: RefreshGuard) {
    crate::spawn_task(async move {
        let _guard = guard;
        match assets::refresh().await {
            Ok(release) => {
                logging::log(
                    "[Subscription]",
                    &format!("🔎 代理内核已发现上游最新版 {}", release.version),
                );
                // 版本变了，「可更新到 X」的判据就变了 —— 让界面下次轮询拿到新值
                // （status_json 每次都实时读 assets，不需要额外刷新快照）
            }
            Err(error) => {
                logging::log(
                    "[Subscription]",
                    &format!("⚠️ 查询代理内核上游版本失败（继续使用基线 {KERNEL_VERSION}）: {error}"),
                );
            }
        }
    });
}

/// 内核目录名（`config_dir` 下的子目录，与日志 / updates 同级）
pub const KERNEL_DIR_NAME: &str = "proxy-kernel";

/// 内核的**默认**存放目录：`{config_dir}/proxy-kernel/`
pub fn default_kernel_dir() -> PathBuf {
    crate::paths::config_dir().join(KERNEL_DIR_NAME)
}

/// 内核目录：配置里 `kernelDir` 写了**绝对路径**就用它，否则回落默认目录。
///
/// 「写坏回落而不是报错」与本项目其它目录型配置（`logDir`）同一取向：这里报错
/// 会让内核功能整个不可用，而「手改配置写了个相对路径」最多是配置不规范。
/// 目录本身未必存在 —— 下载时才 `create_dir_all`（改目录后第一次下载就建好）。
pub fn kernel_dir() -> PathBuf {
    crate::server::config::kernel_dir_raw()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(default_kernel_dir)
}

/// 进程级账号存储句柄（bootstrap 时 install 一次）。
///
/// 内核的 lazy listeners（`runtime::allocate_listeners`）要回答「哪些节点该开
/// 监听器」—— 其中**账号引用**那一半的答案在账号存储里，而 worker 是独立任务、
/// 拿不到 `ServerState`。与 `proxy_pool::install` 同一形态：bootstrap 把句柄装
/// 进来，runtime 用它读引用集合。`None`（库不可用）时引用集合按空处理 —— 账号
/// 引用的节点一个都不开，但**测试钉住的节点照常开**（那一半在代理池里，与账号
/// 库无关，见 `runtime::listener_node_keys`），节点仍镜像进池、可恢复。
static STORE: OnceLock<Option<AccountStore>> = OnceLock::new();

/// 接线（`ServerState::bootstrap` 调用）。重复调用无副作用。
pub fn install_store(store: Option<AccountStore>) {
    let _ = STORE.set(store);
}

fn account_store() -> Option<&'static AccountStore> {
    STORE.get().and_then(Option::as_ref)
}

/// 当前平台可安装的发布资产（版本 + 文件名 + 压缩包 sha256）。
///
/// ── 2026-12-15 语义变更 ─────────────────────────────────────
/// 原来返回 `(&'static str, &'static str)`（名字 + 写死的 sha256），因为那时
/// 只有一张静态表。现在查到上游就用上游的 tag 与 asset digest，两者都是运行
/// 期字符串，所以返回 [`assets::Release`] —— **它同时带版本号**，下载 / 安装
/// 也就不必再读 `KERNEL_VERSION`。
///
/// 不支持的平台返回 None（界面提示「暂不支持的平台」；内核是 Go 预编译
/// 二进制，官方 Release 只出这几组）。
pub fn asset_for_current_platform() -> Option<assets::Release> {
    assets::current()
}

/// 内核二进制的期望文件名（下载后统一改名到它，config / 状态文件引用固定名）
pub fn kernel_binary_name() -> &'static str {
    if std::env::consts::OS == "windows" {
        "mihomo.exe"
    } else {
        "mihomo"
    }
}

/// 内核是否已安装（`current` 指针 → 版本目录 → 二进制 + `.ok` 标记，缺一不可；
/// 旧布局的根目录 exe 也算，见 `layout::resolve_install`）
pub fn installed() -> bool {
    layout::installed()
}

// ─── 一条订阅的输入形态 ─────────────────────────────────────

/// worker 命令携带的订阅清单项（api 层从 `core::subscriptions` 的条目构造）。
///
/// 放在输入里而不是让 worker 回读订阅模块：订阅存储（`core::subscriptions`）
/// 依赖本模块的 `ProviderInput` 类型做「已启用清单」的构造，反向依赖会让
/// 两个模块成环 —— 命令带全量输入，worker 不认识订阅存储。
#[derive(Clone, Debug)]
pub struct ProviderInput {
    /// 订阅 id（同时是 mihomo proxy-provider 的名字前缀：`sub_<id>`）
    pub id: String,
    /// 订阅名（代理池节点条目的命名来源）
    pub name: String,
    /// 订阅链接（本地文件订阅为空串）
    pub url: String,
    /// 本地 YAML 原文（`kind: local` 的订阅才有；http 订阅为空串）。
    ///
    /// **content 非空 = file provider**（配置生成与文件落位都以它判别，不另设
    /// kind 字段 —— 订阅存储侧已保证 local 条目的 content 必非空，空内容进
    /// 不了库）。内容不写死在配置里：runtime 每次重启前把它写进 provider
    /// 缓存位（`providers/sub_<id>.yaml`），内核照普通 file provider 读它。
    pub content: String,
}

/// 内核状态快照（worker 每步操作后更新；status_json 读它）
pub struct StatusSnapshot {
    pub running: bool,
    pub controller_port: Option<u16>,
    pub listener_count: usize,
    pub last_error: Option<String>,
    /// 各订阅最后一次成功同步：`subId → {name, count, at}`
    pub provider_sync: Map<String, Value>,
    pub download: DownloadProgress,
    pub import: ImportProgress,
    /// 手动关闭闩：「关闭内核」（[`request_halt`]）置位，任何 Restart 执行时
    /// 清零。置位期间测试 / 保存引用 / 订阅同步不再悄悄把内核拉起来，
    /// 改为提示先点「启动内核」。
    pub halted: bool,
}

/// 下载进度（状态机：idle → downloading → done / error / canceled）
///
/// `canceled` 是**用户按了「停止下载」**（不是失败）：临时压缩包已删掉，
/// 界面既不报错也不提示重试，回到「可以重新开始」的形态。
pub struct DownloadProgress {
    pub state: &'static str,
    pub received: u64,
    pub total: u64,
    pub error: Option<String>,
}

pub struct ImportProgress {
    pub id: String,
    pub active: bool,
    pub state: &'static str,
    pub error: Option<String>,
    pub start_error: Option<String>,
    pub saved: bool,
}

impl Default for ImportProgress {
    fn default() -> Self {
        Self { id: String::new(), active: false, state: "idle", error: None, start_error: None, saved: true }
    }
}

impl Default for StatusSnapshot {
    fn default() -> Self {
        Self {
            running: false,
            controller_port: None,
            listener_count: 0,
            last_error: None,
            provider_sync: Map::new(),
            download: DownloadProgress {
                state: "idle",
                received: 0,
                total: 0,
                error: None,
            },
            import: ImportProgress::default(),
            halted: false,
        }
    }
}

static STATUS: Mutex<Option<StatusSnapshot>> = Mutex::new(None);

fn patch_status(f: impl FnOnce(&mut StatusSnapshot)) {
    let mut guard = match STATUS.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let snapshot = guard.get_or_insert_with(StatusSnapshot::default);
    f(snapshot);
}

fn with_status<R>(f: impl FnOnce(&StatusSnapshot) -> R) -> R {
    let guard = match STATUS.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let default = StatusSnapshot::default();
    f(guard.as_ref().unwrap_or(&default))
}

// ─── worker（单条命令队列，串行消费）────────────────────────

enum Command {
    /// 重建配置 + 启动 / 重启内核（订阅增删改后都走它）
    Restart(Vec<ProviderInput>),
    /// 强制刷新一条订阅的内容（mihomo 的 provider 强制拉取），节点集合
    /// 变了才重建配置
    Refresh { sub_id: String, providers: Vec<ProviderInput> },
    /// 下载内核；带非空 providers 时下完自动拉起
    Download { providers: Vec<ProviderInput>, permit: import::InstallPermit },
    Import(import::Job),
    /// 停掉内核并删除已下载的内核（二进制 / 配置 / 端口映射）
    Remove,
    /// 停掉内核。`clear_pool` = 是否把订阅节点镜像一并摘掉：
    ///   · `true`  ——「一条启用订阅都不剩」的自动停（订阅删光 / 全部禁用后调用），
    ///              镜像要清（理由见 execute 分支里的说明）；
    ///   · `false` —— 手动「关闭内核」（内核状态条的按钮）：订阅还在、账号引用
    ///              还在，池条目与端口注册表**原样保留**，「启动内核」后原位
    ///              恢复（端口沿用注册表，账号引用不漂移）。
    Stop { clear_pool: bool },
}

static SENDER: OnceLock<mpsc::UnboundedSender<Command>> = OnceLock::new();

/// 投递命令；worker 未启动时静默丢弃（bootstrap 顺序保证先 spawn，
/// 这里只防极端时序 —— 丢了命令的代价是「这次操作没生效」，不是崩）。
fn send(command: Command) {
    if let Some(sender) = SENDER.get() {
        let _ = sender.send(command);
    }
}

/// 起 worker（bootstrap 调用一次；重复调用无副作用 —— sender 只 set 一次）。
///
/// 起 worker 之前先做两件磁盘上的事（都是 best-effort，失败不影响功能）：
///   ① `layout::migrate_legacy()`：老布局的根目录 `mihomo.exe` 搬进
///      `versions/<版本>/` —— 必须赶在自动拉起内核**之前**做，否则内核一跑
///      起来，运行中的 exe 就 rename 不动了；
///   ② `layout::cleanup_residue()`：清半截下载包、解压暂存目录、回收位与
///      不被指针引用的旧版本目录。
///
/// 另外**异步**查一次上游最新 release（[`kick_refresh`]）：这是 `await` 的
/// 网络请求，绝不能阻塞启动路径 —— 查不到就走基线，功能不受影响。
pub fn spawn_worker() {
    layout::migrate_legacy();
    layout::cleanup_residue();
    kick_refresh();
    let (tx, mut rx) = mpsc::unbounded_channel::<Command>();
    if SENDER.set(tx).is_err() {
        return;
    }
    crate::spawn_task(async move {
        while let Some(command) = rx.recv().await {
            // 单 worker 串行：每条命令跑完（含内核重启与节点同步）才收下一条
            execute(command).await;
        }
    });
}

async fn execute(command: Command) {
    match command {
        Command::Restart(providers) => {
            // 启动 / 重启 = 用户明确要内核起来，手动关闭闩在此清零
            patch_status(|snapshot| {
                snapshot.halted = false;
                snapshot.download.error = None;
            });
            if let Err(error) = runtime::run_restart(&providers).await {
                patch_status(|snapshot| {
                    snapshot.last_error = Some(error.clone());
                    snapshot.running = false;
                });
                logging::log("[Subscription]", &format!("❌ 内核启动失败: {error}"));
            }
        }
        Command::Refresh { sub_id, providers } => {
            if let Err(error) = runtime::run_refresh(&sub_id, &providers).await {
                patch_status(|snapshot| {
                    snapshot.last_error = Some(error.clone());
                });
                logging::log("[Subscription]", &format!("❌ 订阅刷新失败: {error}"));
            }
        }
        Command::Download { providers, permit: _permit } => {
            match download::run_download().await {
                Ok(download::DownloadOutcome::Done) => {
                    patch_status(|snapshot| {
                        snapshot.download.state = "done";
                        snapshot.download.error = None;
                        snapshot.last_error = None;
                    });
                    logging::log(
                        "[Subscription]",
                        // 报**装上**的版本而不是可安装的版本：两者在「下载途中
                        // 上游又发了一版」时可能不同，日志要能对得上磁盘
                        &format!(
                            "✅ 代理内核 {} 下载完成",
                            layout::installed_version().unwrap_or_else(current_version)
                        ),
                    );
                    // 下完自动拉起（有启用的订阅才有意义；没有时用户之后点重启）
                    if !providers.is_empty() {
                        if let Err(error) = runtime::run_restart(&providers).await {
                            patch_status(|snapshot| {
                                snapshot.last_error = Some(error.clone());
                                snapshot.running = false;
                            });
                            logging::log("[Subscription]", &format!("❌ 内核启动失败: {error}"));
                        }
                    }
                }
                // 用户按了停止：不是失败，**不写 last_error**（那是给「真出错」留的
                // 位置，写进去会让内核状态条上挂着一条用户自己按出来的红字）
                Ok(download::DownloadOutcome::Canceled) => {
                    patch_status(|snapshot| {
                        snapshot.download.state = "canceled";
                        snapshot.download.received = 0;
                        snapshot.download.total = 0;
                        snapshot.download.error = None;
                    });
                    logging::log("[Subscription]", "⏹️ 已停止下载代理内核（临时文件已删除）");
                }
                Err(error) => {
                    patch_status(|snapshot| {
                        snapshot.download.state = "error";
                        snapshot.download.error = Some(error.clone());
                        snapshot.last_error = Some(error.clone());
                    });
                    logging::log("[Subscription]", &format!("❌ 内核下载失败: {error}"));
                }
            }
        }
        Command::Import(job) => {
            let import::Job { source, dir, replace, providers, permit: _permit } = job;
            match import::run(source, dir, replace, providers).await {
                Ok(result) => patch_status(|snapshot| {
                    snapshot.import.active = false;
                    snapshot.import.state = "done";
                    snapshot.import.saved = result.saved;
                    snapshot.import.start_error = result.start_error.clone();
                    snapshot.last_error = result.start_error;
                }),
                Err(error) => {
                    log_line(&format!("❌ 手动导入代理内核失败: {error}"));
                    patch_status(|snapshot| {
                        snapshot.import.active = false;
                        snapshot.import.state = "error";
                        snapshot.import.error = Some(error);
                    });
                }
            }
        }
        Command::Remove => {
            // 先停进程再动文件：Windows 上运行中的 exe 删不掉（共享冲突）。
            // 两步都做：cleanup_stale_kernel 收拾上次运行遗留的（pid 从状态文件里来，
            // 控制器的 secret 对上才杀），stop_kernel 收当前这个子进程句柄 ——
            // 只做后者时，遗留进程占着二进制会让删除失败。
            //
            // 但**不再依赖「进程一定停干净」**：uninstall 会先摘 current 指针
            // （之后 installed() 立刻为 false），删不掉的文件改名进回收位，
            // 下次启动由 layout::cleanup_residue 清 —— 用户的操作不被一个还活着
            // 的进程挡住。
            runtime::cleanup_stale_kernel().await;
            runtime::stop_kernel().await;
            // 删之前先记下磁盘上是哪个版本：uninstall 之后指针已摘，
            // installed_version() 会是 None，日志里就没法说「删的是哪一版」
            let removed_version = layout::installed_version().unwrap_or_else(current_version);
            match download::uninstall() {
                Ok(outcome) => {
                    // 内核没了 = 订阅节点的监听器全没了：端口必须一起回收，否则
                    // 池里那些地址指向的是**没人监听**的端口，界面上却看着像能用。
                    // 不摘条目（保 id / 保账号引用），只把端口置空 —— 重装内核后
                    // 同步按 providerId + node 原位写回，见该函数的说明。
                    match proxy_pool::unprovision_subscription_nodes() {
                        Ok(changes) if changes > 0 => logging::log(
                            "[Subscription]",
                            &format!("🔄 已回收 {changes} 个订阅节点的监听端口"),
                        ),
                        Ok(_) => {}
                        Err(error) => logging::log(
                            "[Subscription]",
                            &format!("❌ 回收订阅节点端口失败: {error}"),
                        ),
                    }
                    // 整份状态回到初始：上一次运行的端口 / 监听器数 / 各订阅同步
                    // 记录（订阅表里的「N 个节点」「上次同步」由它注入）都不再成立；
                    // 保留 last_error 才是错的（那说的是已经不在磁盘上的内核）
                    patch_status(|snapshot| {
                        *snapshot = StatusSnapshot::default();
                    });
                    logging::log(
                        "[Subscription]",
                        &format!("🗑️ 已删除代理内核 {removed_version}（订阅与账号引用保留）"),
                    );
                    if outcome.residue {
                        // 指针已摘（installed 立刻为 false），只是磁盘上还有
                        // 删不掉的残留 —— 如实说一句，别让用户以为目录是空的
                        logging::log(
                            "[Subscription]",
                            &format!(
                                "🧹 仍有残留文件未能删除（{}），将在下次启动时清理",
                                outcome.detail.as_deref().unwrap_or("被进程占用")
                            ),
                        );
                    }
                }
                Err(error) => {
                    patch_status(|snapshot| {
                        snapshot.last_error = Some(error.clone());
                    });
                    logging::log("[Subscription]", &format!("❌ 删除内核失败: {error}"));
                }
            }
        }
        Command::Stop { clear_pool } => {
            runtime::stop_kernel().await;
            if clear_pool {
                // 一条启用订阅都不剩 → 订阅节点镜像一并清空（空目标集合 = 摘掉
                // 全部 subscription 条目，见 `proxy_pool::sync_subscription_nodes`）。
                //
                // **必须在停内核这条路径上清**：只有「还有其它启用订阅」时才会走
                // 重启路径顺带同步，删掉最后一条订阅时若不清，节点镜像就留在池里
                // 成了孤儿 —— 归属订阅已不存在，界面上挂着且删不掉（实测踩过）。
                // 手动「关闭内核」（clear_pool=false）**不清**：订阅与引用都还在，
                // 清了会让账号引用全部悬空、重开内核后条目换新 id。
                sync_nodes_to_pool(&[]);
            }
            patch_status(|snapshot| {
                snapshot.running = false;
                // 手动「关闭内核」置闩（测试 / 保存引用不再悄悄重启内核）；
                // 自动停（clear_pool=true）不置 —— 那是「没订阅了」，不是用户
                // 要内核一直停着。
                snapshot.halted = !clear_pool;
            });
        }
    }
}

// ─── 公开操作（api 层入口）─────────────────────────────────

/// 请求下载内核；`providers` 非空时下完自动拉起。
///
/// 下载参数（出口线路 / 存放目录）**不在命令里带**：它们是配置项
/// （`kernelProxy` / `kernelDir`），api 层在投命令之前就已落盘 —— 命令里再带
/// 一份就等于同一件事有两个真相，而 worker 执行时刻读配置拿到的必然是最新的
/// 那个（包括「投命令之后又改了一次设置」的极端时序）。
pub fn request_download(providers: Vec<ProviderInput>, permit: import::InstallPermit) {
    // 新一轮下载：上一轮可能残留的「停止」请求作废。要在这里清而不是在
    // download::run_download 里清 —— 「点下载」与「worker 真正开跑」之间隔着
    // 队列（前面可能排着一次内核重启），这期间用户点停止必须算数。
    download::reset_cancel();
    patch_status(|snapshot| {
        snapshot.download.state = "downloading";
        snapshot.download.received = 0;
        snapshot.download.total = 0;
        snapshot.download.error = None;
    });
    send(Command::Download { providers, permit });
}

pub fn request_import(source: import::Source, dir: PathBuf, replace: bool, providers: Vec<ProviderInput>, permit: import::InstallPermit) -> Result<String, String> {
    let sender = SENDER.get().ok_or_else(|| "内核任务队列尚未就绪".to_string())?;
    if sender.is_closed() { return Err("内核任务队列已经停止".to_string()); }
    let mut random = [0u8; 16];
    getrandom::getrandom(&mut random).map_err(|error| format!("无法创建内核导入任务: {error}"))?;
    let id: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    patch_status(|snapshot| {
        snapshot.import = ImportProgress { id: id.clone(), active: true, state: "queued", ..Default::default() };
    });
    if sender.send(Command::Import(import::Job { source, dir, replace, providers, permit })).is_err() {
        patch_status(|snapshot| {
            snapshot.import.active = false;
            snapshot.import.state = "error";
            snapshot.import.error = Some("内核任务队列已经停止".to_string());
        });
        return Err("内核任务队列已经停止".to_string());
    }
    Ok(id)
}

pub(super) fn import_phase(state: &'static str) {
    patch_status(|snapshot| { snapshot.import.state = state; });
}

pub(super) fn reset_runtime_snapshot() {
    patch_status(|snapshot| {
        snapshot.running = false;
        snapshot.controller_port = None;
        snapshot.listener_count = 0;
        snapshot.last_error = None;
        snapshot.provider_sync.clear();
    });
}

/// 请求停止正在进行的下载（界面上的「停止下载」）。
///
/// ── 为什么不走命令队列（本模块唯一的例外）────────────────────
/// 队列是串行消费的，而「正在下载」这件事本身就意味着 worker 正**阻塞在**
/// 队列里 —— 这时候投一条 Cancel 只会排在下载后面，等它执行时下载早已结束。
/// 所以这里直接置一个原子标志，下载循环每个分片读一次；返回 false 表示当前
/// 没有在下载（调用方据此报「没有正在进行的下载」而不是假装停成功了）。
pub fn request_cancel_download() -> bool {
    let downloading = with_status(|snapshot| snapshot.download.state == "downloading");
    if !downloading {
        return false;
    }
    download::request_cancel();
    true
}

/// 请求启动 / 重启内核（重建配置：订阅增删改、手动重启都走它）。
pub fn request_restart(providers: Vec<ProviderInput>) {
    send(Command::Restart(providers));
}

/// 请求强制刷新一条订阅的内容。
pub fn request_refresh(sub_id: String, providers: Vec<ProviderInput>) {
    send(Command::Refresh { sub_id, providers });
}

/// 请求停掉内核并**清空订阅节点镜像**（一条启用订阅都不剩时调用；
/// 空跑的内核只会白占端口）。
pub fn request_stop() {
    send(Command::Stop { clear_pool: true });
}

/// 请求**手动关闭**内核（内核状态条的「关闭内核」）。
///
/// 与 [`request_stop`] 的唯一区别是**不清订阅节点镜像**：订阅与账号引用都在，
/// 池条目与端口注册表原样保留，「启动内核」（`request_restart`）后原位恢复。
/// 已停止时是幂等的 no-op（stop_kernel 没有子进程可停，直接落状态）。
pub fn request_halt() {
    send(Command::Stop { clear_pool: false });
}

/// 手动关闭闩当前是否置位（见 [`StatusSnapshot::halted`]）。
///
/// 「测试 / 保存引用 / 订阅同步」这些路径在置位时**不投 Restart 命令** ——
/// 静默把内核带起来会推翻用户刚刚按下的「关闭」；改由各自路径提示
/// 「先点启动内核」。
pub fn is_manually_halted() -> bool {
    with_status(|snapshot| snapshot.halted)
}

/// 请求停掉内核并删除已下载的内核（界面上的「删除内核」）。
///
/// 走命令队列而不是直接在 handler 里删文件：删除与重启 / 下载会互相踩
/// （删到一半来个 Restart 会按半截目录启动），串行化是这一模块的唯一约定。
pub fn request_remove() {
    send(Command::Remove);
}

/// 状态 JSON（GET /api/subscriptions 与列表响应共用）。
///
/// `running` 是快照与**实际探活**的合取：worker 只在自己的操作里更新
/// running，内核进程在两次操作之间崩溃时快照还是 true —— 这里补一次
/// 本地端口探活（connect 到控制端口，毫秒级），状态不符时如实报 false。
pub fn status_json() -> Value {
    // 打开订阅页 / 轮询状态时顺手补一次上游查询（内部节流，重复调用安全）。
    // 放在这里而不是只在启动时查一次：启动那一刻常常是开机没网，等用户真正
    // 打开订阅页时网络早就通了。
    kick_refresh();
    let release = assets::current();
    let upstream_version = assets::upstream_version();
    let refresh_error = assets::refresh_error();
    with_status(|snapshot| {
        let controller_port = snapshot.controller_port;
        let snapshot_running = snapshot.running;
        let listener_count = snapshot.listener_count;
        let last_error = snapshot.last_error.clone();
        let provider_sync = snapshot.provider_sync.clone();
        let download_state = snapshot.download.state;
        let download_received = snapshot.download.received;
        let download_total = snapshot.download.total;
        let download_error = snapshot.download.error.clone();
        let halted = snapshot.halted;
        let running = snapshot_running
            && controller_port
                .map(|port| controller_alive(port))
                .unwrap_or(false);
        json!({
            "installed": installed(),
            // 当前**可安装**的版本：上游查到就是上游最新版，否则是基线。
            // 前端 `kernelUpdateTarget()` 拿它跟 `installedVersion` 比，
            // 比出「磁盘上的更旧」就显示「可更新到 X」徽标 + 「更新内核」按钮。
            "version": release.as_ref().map(|release| release.version.clone()),
            // 磁盘上实际生效的版本（版本化目录后可能与 `version` 不同 ——
            // 已装的是旧版、或者手动导入了别的版本）；未安装为 null
            "installedVersion": layout::installed_version(),
            // 版本来源：true = 上游 API 实时查到；false = 静态基线兜底。
            // 界面据此说明「为什么显示的是基线版本」（比如直连被墙）。
            "versionFromUpstream": release.as_ref().map(|release| release.from_upstream),
            // 上游最新版（查到才有；与 version 相同，单列出来是为了让界面
            // 能区分「这是上游查到的」和「这是兜底基线」）
            "upstreamVersion": upstream_version,
            // 最近一次查上游失败的原因（成功为 null）—— 界面上就是那一行灰字
            "versionCheckError": refresh_error,
            // 卸载后仍有删不掉的文件（已移入回收位，下次启动清理）：界面据此
            // 说明「已卸载，残留稍后清理」，而不是假装磁盘上什么都没有
            "pendingCleanup": layout::pending_cleanup(),
            "asset": release.as_ref().map(|release| release.name.clone()),
            "downloadUrl": release.as_ref().map(|release| release.download_url()),
            "releaseUrl": assets::release_url(),
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "binaryName": kernel_binary_name(),
            "maxImportBytes": import::MAX_FILE_BYTES,
            "sha256": release.as_ref().map(|release| release.archive_sha256.clone()),
            "installBusy": import::busy(),
            "import": {
                "id": snapshot.import.id,
                "active": snapshot.import.active,
                "state": snapshot.import.state,
                "error": snapshot.import.error,
                "startError": snapshot.import.start_error,
                "saved": snapshot.import.saved,
            },
            "running": running,
            "controllerPort": controller_port,
            "listenerCount": listener_count,
            // 统一测试口（「网络代理」页的节点测试全走它；见 runtime::select_test_node）
            "testPort": runtime::test_port(),
            "kernelDir": kernel_dir().to_string_lossy(),
            // 默认目录单列一个读数：下载弹窗要给「恢复默认」一个具体的目标值
            // （界面不该自己去拼 `{config_dir}/proxy-kernel`，那是后端的布局）
            "kernelDirDefault": default_kernel_dir().to_string_lossy(),
            // 已存的下载线路（描述形态，与 /api/update/proxy 同口径）：
            // 弹窗用它把「当前选的是哪条」显示出来 —— null = 默认链
            "downloadProxy": crate::server::core::proxies::describe_account_proxy(
                crate::server::config::kernel_proxy().as_ref(),
            ),
            "lastError": last_error,
            // 手动关闭闩（前端用它把停止态的文案从「已停止」换成「已手动关闭」）
            "halted": halted,
            "providerSync": provider_sync,
            "download": {
                "state": download_state,
                "received": download_received,
                "total": download_total,
                "error": download_error,
            },
        })
    })
}

/// 控制端口探活（本地 TCP connect，超时 300ms）
fn controller_alive(port: u16) -> bool {
    let address = format!("127.0.0.1:{port}");
    std::net::ToSocketAddrs::to_socket_addrs(&address)
        .ok()
        .and_then(|mut addresses| addresses.next())
        .map(|address| TcpStream::connect_timeout(&address, Duration::from_millis(300)).is_ok())
        .unwrap_or(false)
}

/// 停机钩子（backend::shutdown 调）：best-effort 杀掉内核子进程。
///
/// worker 可能正阻塞在下一条命令上（收不到 Stop 也要杀），所以这里直接
/// 碰 runtime 里的子进程句柄，不走命令队列。
pub fn shutdown() {
    runtime::kill_child();
    logging::log("[Subscription]", "🛑 已停止代理内核");
}

// ─── 给 runtime / download 的共享小件 ───────────────────────

/// 把节点集合镜像进代理池（runtime 在内核同步完成后调用）。
///
/// 目标类型定义在 proxy_pool（`SubscriptionNodeTarget`）：本模块 → proxy_pool
/// 单向依赖，proxy_pool 不反过来认识内核（订阅条目的端口存在条目自身里，
/// 解析不需要查内核状态）。
///
/// 引用集合在这里取：worker 是独立任务、拿不到 `ServerState`，账号引用只有
/// 装进来的那个 `AccountStore` 知道（见 [`account_store`]）。取不到时按空处理
/// —— 那种情况下「已消失节点」的条目会被清理，而它们本来也解析不出端口。
///
/// 镜像完成后，**待测清单**（本次新建 ∪ 存量里从没测过）交给
/// [`spawn_auto_test`] 在后台自动测速（开关见
/// `proxy_settings::auto_test_after_sync`）。
pub fn sync_nodes_to_pool(targets: &[proxy_pool::SubscriptionNodeTarget]) {
    let referenced = proxy_pool::usage::referenced_pool_ids(account_store());
    match proxy_pool::sync_subscription_nodes(targets, &referenced) {
        Ok(report) => {
            if report.changes > 0 {
                logging::log(
                    "[Subscription]",
                    &format!("🔄 已同步订阅节点到代理池（{} 项变更）", report.changes),
                );
            }
            spawn_auto_test(report.pending, report.added);
        }
        Err(error) => logging::log("[Subscription]", &format!("❌ 节点同步代理池失败: {error}")),
    }
}

// ─── 同步后自动测速 ───────────────────────────────────────────
//
// ── 为什么要有它 ────────────────────────────────────────────
// 新同步进来的条目 `lastTest` 是 null，界面显示「未检测」。过去同步只镜像
// 不测速，于是每次内核重启 / 订阅刷新都会攒下一批「未检测」，用户只能手动点
// 一键测速。2026-12-10 实测：一次重启攒了 152 条（12-09 23:36 那批 14 条 +
// 12-10 12:31 那批 138 条），用户的反馈是「又变成未检测了」——「又」字说明
// 这已经是第 N 次。根因不在测速链路（`/proxies/{alias}/delay` 一直是通的），
// 而在「没有任何自动测速机制」：全仓搜 `auto_test` / `自动测速` 零命中。
//
// 走内核 `/proxies/{alias}/delay` 而不是统一测试口：后者要切策略组（内核全局
// 状态），必须串行；前者一条不改全局状态、天然可并发，Clash Verge 一键测速
// 快就是这个原因（见 `runtime::delay_test_node` 的说明）。

/// 自动测速是否有一轮在跑。连续两次重启（用户连点、或重启后紧接着刷新订阅）
/// 不该叠两批探测去抢内核的探测队列。
static AUTO_TEST_RUNNING: AtomicBool = AtomicBool::new(false);

/// 单条超时：与 `api::proxies::FAST_TEST_TIMEOUT_MS`、`egress::test_proxy_fast`
/// 同一口径（5 秒）。一条死节点不该拖住整批。
const AUTO_TEST_TIMEOUT_MS: u64 = 5_000;

/// 并发度。内核 delay 接口可并发，但要给内核留余量 —— 一次上百条全打进去会
/// 把订阅节点的探测队列塞满，反而拖慢正在用的线路。
const AUTO_TEST_CONCURRENCY: usize = 8;

/// 攒够这么多条就落一次盘：界面上分批出现结果，而不是等全部跑完才一起亮。
const AUTO_TEST_FLUSH_BATCH: usize = 16;

/// 跑完（含 panic）把 [`AUTO_TEST_RUNNING`] 放回去的守卫。
///
/// 用 Drop 而不是在函数末尾 `store(false)`：后台任务里任何一处 panic 都会跳过
/// 末尾那句，标记就永久卡在 true —— 之后再也不会有自动测速，而且**没有任何
/// 报错**，是最难查的那类失效。
struct AutoTestGuard;

impl Drop for AutoTestGuard {
    fn drop(&mut self) {
        AUTO_TEST_RUNNING.store(false, Ordering::SeqCst);
    }
}

/// 把待测的订阅节点交给后台自动测速（不阻塞调用方）。
///
/// 调用方是内核 worker（单 worker 串行）：在这里 `.await` 整批测速会把队列堵
/// 上几十秒，期间用户点什么都没反应，所以一律 spawn 出去。
///
/// `pending` 是「本次新建 ∪ 存量里从没测过」的合集（见
/// `proxy_pool::SubscriptionSyncReport`），`added` 只是其中新建的那部分计数，
/// 单独传进来是为了日志能把两个数说清（「新增 3 个 / 待测 152 个」）。
fn spawn_auto_test(pending: Vec<proxy_pool::PendingTestNode>, added: usize) {
    if pending.is_empty() {
        return;
    }
    let total = pending.len();
    if !proxy_settings::auto_test_after_sync() {
        logging::log(
            "[Proxies]",
            &format!("🧪 待测 {total} 个节点（新增 {added}；自动测速已关闭，跳过；可在「网络代理」页的设置里打开）"),
        );
        return;
    }
    if AUTO_TEST_RUNNING.swap(true, Ordering::SeqCst) {
        logging::log(
            "[Proxies]",
            &format!("🧪 待测 {total} 个节点（新增 {added}；上一轮自动测速还没跑完，本轮跳过）"),
        );
        return;
    }
    crate::spawn_task(async move {
        let _guard = AutoTestGuard;
        run_auto_test(pending, added).await;
    });
}

/// 逐条问内核延迟并落库（[`spawn_auto_test`] 的后台体）。
async fn run_auto_test(pending: Vec<proxy_pool::PendingTestNode>, added: usize) {
    let total = pending.len();
    let configured = proxy_settings::test_url();
    let target_url = configured
        .as_deref()
        .unwrap_or(proxy_settings::DEFAULT_TEST_URL)
        .to_string();
    logging::log(
        "[Proxies]",
        &format!(
            "🧪 开始自动测速 {total} 个节点（新增 {added}，并发 {AUTO_TEST_CONCURRENCY}，单条 {AUTO_TEST_TIMEOUT_MS}ms）"
        ),
    );
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(AUTO_TEST_CONCURRENCY));
    let mut handles = Vec::with_capacity(total);
    for entry in pending {
        let slots = slots.clone();
        let url = target_url.clone();
        handles.push(crate::spawn_task(async move {
            // Err 只在信号量被关闭时出现（本函数没有关闭它的路径），按跳过处理
            let Ok(_permit) = slots.acquire_owned().await else {
                return None;
            };
            let started = logging::now_ms();
            match runtime::delay_test_node(&entry.provider_id, &entry.node, AUTO_TEST_TIMEOUT_MS, &url)
                .await
            {
                Ok(probe) => Some((
                    entry.id,
                    proxy_pool::TestOutcome {
                        success: probe.delay_ms.is_some(),
                        // delay 接口不回出口 IP（只有统一测试口那条路才查），
                        // 与 `api::proxies::fast_test` 保持一致留空
                        ip: String::new(),
                        duration_ms: probe
                            .delay_ms
                            .unwrap_or_else(|| logging::now_ms().saturating_sub(started)),
                        error: probe.error,
                    },
                )),
                Err(message) => {
                    // 「节点不在订阅里 / 内核里没有这个节点」是**该节点本身**的问题
                    // （机场把失效节点移除了，但镜像条目还挂着）：写一条失败记录，
                    // 让界面显示「失败 · 原因」而不是永远停在「未检测」—— 后者会让
                    // 用户以为自动测速没生效。
                    //
                    // 其余错误（内核没装 / 手动停着 / 控制器没监听 / 请求失败）是
                    // **全局**问题，整批都测不了：跳过不写，免得把一批好节点染成
                    // 「失败」。这种情况下一次重启会重来。
                    if message.contains("不在订阅") || message.contains("没有这个节点") {
                        Some((
                            entry.id,
                            proxy_pool::TestOutcome {
                                success: false,
                                ip: String::new(),
                                duration_ms: logging::now_ms().saturating_sub(started),
                                error: Some(message),
                            },
                        ))
                    } else {
                        logging::log(
                            "[Proxies]",
                            &format!("🧪 自动测速跳过「{}」: {message}", entry.name),
                        );
                        None
                    }
                }
            }
        }));
    }

    let mut buffer: Vec<(String, proxy_pool::TestOutcome)> = Vec::new();
    let (mut ok, mut failed, mut skipped) = (0usize, 0usize, 0usize);
    for handle in handles {
        match handle.await {
            Ok(Some((id, outcome))) => {
                if outcome.success {
                    ok += 1;
                } else {
                    failed += 1;
                }
                buffer.push((id, outcome));
                if buffer.len() >= AUTO_TEST_FLUSH_BATCH {
                    flush_auto_test(&mut buffer);
                }
            }
            Ok(None) => skipped += 1,
            Err(error) => {
                skipped += 1;
                logging::log("[Proxies]", &format!("🧪 自动测速任务异常: {error}"));
            }
        }
    }
    flush_auto_test(&mut buffer);
    logging::log(
        "[Proxies]",
        &format!("🧪 自动测速完成：{total} 个节点，✅ {ok} 可用 / ❌ {failed} 不通 / ⏭ {skipped} 跳过"),
    );
}

/// 把攒下的一批结果一次写进池（见 `proxy_pool::record_tests` 的批量理由）。
fn flush_auto_test(buffer: &mut Vec<(String, proxy_pool::TestOutcome)>) {
    if buffer.is_empty() {
        return;
    }
    match proxy_pool::record_tests(buffer.as_slice()) {
        Ok(written) if written < buffer.len() => logging::log(
            "[Proxies]",
            &format!(
                "🧪 自动测速结果写入 {written} 条（{} 条已被删除或来源不再支持，跳过）",
                buffer.len() - written
            ),
        ),
        Ok(_) => {}
        Err(error) => logging::log("[Proxies]", &format!("❌ 自动测速结果落库失败: {error}")),
    }
    buffer.clear();
}

/// Arc 包装的控制器端口记录（runtime 写快照用）
pub fn record_running(controller_port: Option<u16>, listener_count: usize, error: Option<String>) {
    patch_status(|snapshot| {
        snapshot.running = error.is_none() && controller_port.is_some();
        snapshot.controller_port = controller_port;
        snapshot.listener_count = listener_count;
        snapshot.last_error = error;
    });
}

/// 记录一次订阅同步成功（runtime 的 provider 轮询后调用）
pub fn record_provider_sync(sub_id: &str, sub_name: &str, count: usize) {
    patch_status(|snapshot| {
        snapshot.provider_sync.insert(
            sub_id.to_string(),
            json!({
                "name": sub_name,
                "count": count,
                "at": logging::now_ms(),
            }),
        );
    });
}

/// 记一条内核运行日志（runtime / download 共用；控制台 + 运行日志一条口径）
pub fn log_line(message: &str) {
    logging::log("[Subscription]", message);
}

/// 记下载进度（download 在流式落盘时调用，界面轮询渲染）。
pub fn record_download_progress(received: u64, total: u64) {
    patch_status(|snapshot| {
        snapshot.download.received = received;
        snapshot.download.total = total;
    });
}
