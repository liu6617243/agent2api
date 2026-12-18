//! 提供商注册表：把各家实现装进 `Vec<Box<dyn Provider>>`。
//!
//! ── 加一家新 provider 只改这里 ──────────────────────────────
//! 与网关原来的「加一家要改 6 个文件」不同：插件架构下网关不认识具体
//! provider，所以新增一家**只**需要：
//!   1. 在 `src/providers/<name>/` 写实现（实现 `Provider` trait）；
//!   2. 在本文件 `registry()` 里加一行；
//!   3. 在包的 `pack.json` 里 `providers[]` 加一条（界面显示用）。
//!
//! 网关侧零改动 —— 这正是这次重构的核心收益。
//!
//! ── 已下线（2026-12-02，按用户要求）────────────────────────
//! `demo`（示例提供商）、`commandcode`、`modelscope` / `modelscope-intl`、
//! `orcaterm`、`loomy`、`lobsterai` 六份实现已从本包移除，对应的
//! `providers[]` 条目也从 `pack.json` 删掉 —— 插件页不再列出这几家。
//! 实现目录与 feature 一并删除，避免「编译进去了但界面没有」的半死状态。
//!
//! ── 已下线（2026-12-09 / 12-10，按用户要求）─────────────────
//! `zcode`、`qwenwork-intl`、`cline-pass`，以及用户界面里**未启用**的七家：
//! `atomcode`、`kuku`、`monkeycode`、`catpaw`、`accio`（`accio-cn`）、
//! `astudio`、`quwork`。
//!
//! 判据是用户截图里那几个**灰色开关**，与 `plugins.json` 的 `providers{}`
//! 逐条核对一致（关闭的正好是这七家）。留下的九家全部是绿色开关：
//! `raccoon` / `autoclaw` / `workbuddy` / `workbuddy-intl` /
//! `qwenwork` / `trae` / `codearts` / `dumate` / `minimax`。
//!
//! ── 已下线（2026-12-18，按用户要求）─────────────────────────
//! `officeace`（OfficeAce 果办）整个从本包移除：`crates/providers/src/providers/officeace/`
//! 实现目录、feature、注册项、`pack.json` 条目、图标一并删除。它独占的
//! 顶层模块 `dpop.rs`（JSON 形态的 DPoP proof）与 `timeutil.rs`
//! （RFC 3339 → 毫秒）随之删除 —— CodeArts 有自己那版 `providers/codearts/dpop.rs`，
//! 强类型凭据路径不依赖这两个模块。
//!
//! 同样**实现 + feature + 注册 + pack.json 条目 + 文档 + 图标**一起删，
//! 不留「注册了但界面没有」的死实现。要恢复某一家：把目录放回来、加回
//! feature、加回 `registry()` 这行、补 `pack.json` 与 `provider-docs.json`
//! 条目、放回 `assets/<id>.png` —— 缺任何一项都是半死状态。

#[cfg(feature = "codearts")]
pub mod codearts;
#[cfg(feature = "autoclaw")]
pub mod autoclaw;
#[cfg(feature = "qoder")]
pub mod qoder;
#[cfg(feature = "raccoon")]
pub mod raccoon;
#[cfg(feature = "trae")]
pub mod trae;
#[cfg(feature = "workbuddy")]
pub mod workbuddy;
// 通用 Anthropic 出站转换（minimax 在用）。原本挂在 `providers/zcode/` 下
// 用了很久，2026-12-09 删除 zcode 时搬到这里 —— 它从来就不属于任何一家。
// 不带 `#[cfg(feature)]`：minimax 需要它，而 minimax 是独立 feature。
pub mod anthropic;
// 本地新增（非上游）：MiniMax 国内站（账号 / 登录续期 / 签到 / 余额 / 转发）
#[cfg(feature = "minimax")]
pub mod minimax;
#[cfg(feature = "dumate")]
pub mod dumate;

use agent2api_provider_sdk::BoxProvider;

/// 装出这个包提供的全部 provider。
///
/// ── 顺序有意义 ──────────────────────────────────────────────
/// 这个顺序就是 `init` 返回给网关的顺序，而网关的注册表按它排（同 `order`
/// 时）。加新家请加在**末尾** —— 插在中间会让存量用户的界面顺序变一下
/// （没有功能影响，但没必要动）。
pub fn registry() -> Vec<BoxProvider> {
    let mut list: Vec<BoxProvider> = Vec::new();

    // ── 2026-12-10：只保留用户界面里**开着**的十家 ────────────────
    // 用户截图里灰色（未启用）的七家已连实现一起删除：
    // atomcode / kuku / monkeycode / catpaw / accio / astudio / quwork。
    // 判据与 `plugins.json` 的 `providers{}` 逐条核对一致。
    //
    // 2026-12-18：`officeace`（果办）按用户要求整个移除 —— 上面那句「十家」
    // 随之变成九家（raccoon / autoclaw / workbuddy×2 / qwenwork / trae /
    // codearts / dumate / minimax）。
    //
    // 已删除的历史段落（保留结论，别照着旧代码找）：
    // · Cline（2026-12-09）：`cline-pass` 早被主包 `SUSPENDED_IDS` 判停用，
    //   声明与实现对不上，两头一起删。
    // · ZCode（2026-12-09）：用户不用，要装请装上游 zcode 插件；它的三份
    //   Anthropic 通用转换实际归 minimax 用，已搬到 `providers/anthropic/`。

    // Qoder 中国版 / 国际版已下线（2026-12-05）。`qoder` 模块**保留** ——
    // 千问办公与它是同一套协议栈，实现共用（见 `qoder/endpoints.rs` 的模块头）；
    // `QODER_CN` / `QODER_INTL` 两个静态也留着，只是不再注册。
    // 以后要恢复，就在这里加回 `#[cfg(feature = "qoder")] { push(CN); push(INTL); }`。
    //
    // 2026-12-09：`qwenwork-intl` 下线，这里只注册国内版。
    // `Site::QwenworkIntl` 枚举变体**保留**：`provider_id()` 是落盘契约，
    // 存量账号记录里可能还写着 `qwenwork-intl`，删掉变体会让那些账号在
    // `from_provider_id` 上取不到站点（读不出来比读出来但没有界面更糟）。
    #[cfg(feature = "qwenwork")]
    {
        list.push(Box::new(qoder::QWENWORK_CN));
    }

    #[cfg(feature = "raccoon")]
    list.push(Box::new(raccoon::RaccoonProvider));

    // AutoClaw 的两个地区是两个 provider、两个实例（同一份实现按地区参数化）；
    // 2026-12-02 起只保留国内版（`autoclaw-intl` 已下线）。
    #[cfg(feature = "autoclaw")]
    {
        list.push(Box::new(autoclaw::AutoClawProvider::CN));
    }

    // WorkBuddy 的两个地区同样是两个 provider、两个实例
    #[cfg(feature = "workbuddy")]
    {
        list.push(Box::new(workbuddy::WorkBuddyProvider::CN));
        list.push(Box::new(workbuddy::WorkBuddyProvider::INTL));
    }

    #[cfg(feature = "trae")]
    list.push(Box::new(trae::adapter::TraeProvider));

    #[cfg(feature = "codearts")]
    list.push(Box::new(codearts::adapter::CODEARTS));

    // 本地新增（非上游）
    #[cfg(feature = "minimax")]
    list.push(Box::new(minimax::MiniMaxProvider));
    #[cfg(feature = "dumate")]
    list.push(Box::new(dumate::DumateProvider));

    list
}
