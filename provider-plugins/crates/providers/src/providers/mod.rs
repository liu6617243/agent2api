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

#[cfg(feature = "accio")]
pub mod accio;
#[cfg(feature = "codearts")]
pub mod codearts;
#[cfg(feature = "atomcode")]
pub mod atomcode;
#[cfg(feature = "autoclaw")]
pub mod autoclaw;
#[cfg(feature = "catpaw")]
pub mod catpaw;
#[cfg(feature = "kuku")]
pub mod kuku;
#[cfg(feature = "monkeycode")]
pub mod monkeycode;
#[cfg(feature = "officeace")]
pub mod officeace;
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
#[cfg(feature = "astudio")]
pub mod astudio;
// 本地新增（非上游）：MiniMax 国内站（账号 / 登录续期 / 签到 / 余额 / 转发）
#[cfg(feature = "minimax")]
pub mod minimax;
#[cfg(feature = "quwork")]
pub mod quwork;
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

    // Cline 已于 2026-12-09 从本插件移除（整个 `providers/cline/` 目录 +
    // `cline` feature + `pack.json` 条目 + `assets/cline-pass.png` + 文档条目）。
    //
    // 起因是用户发现「界面只有 17 家、`pack.json` 却声明 18 条」：差额就是
    // `cline-pass` —— 它早就被**主包**的 `SUSPENDED_IDS`
    // （`server/core/providers/availability.rs`）判为停用，`serves()` 恒返回
    // false，插件再怎么声明也装不上。既然声明与实现都对不上，索性两头一起删，
    // 让「声明数 == 可见数 == 注册数」。
    //
    // 注意 `cline-free` 更早（2026-12-02）就已下线，所以本模块实际只剩
    // `PASS` 一个实例 —— 删掉它之后 cline 一家都不剩，整个目录才整体移除。
    // **不要只把 `pub mod cline;` 加回来**：还要恢复 feature、pack.json 条目、
    // 文档条目与图标，否则是「编译进去了但界面没有」的半死状态。

    #[cfg(feature = "kuku")]
    list.push(Box::new(kuku::KukuProvider));

    // MonkeyCode 的两个地区是两个 provider、两个实例（同一份实现按地区参数化）；
    // 2026-12-02 起只保留国内版（`monkeycode-intl` 已下线）。
    #[cfg(feature = "monkeycode")]
    {
        list.push(Box::new(monkeycode::MONKEYCODE_CN));
    }

    // Qoder 中国版 / 国际版已下线（2026-12-05）。`qoder` 模块**保留** ——
    // 千问办公与它是同一套协议栈，实现共用（见下一条与 `qoder/endpoints.rs`
    // 的模块头）；`QODER_CN` / `QODER_INTL` 两个静态也留着，只是不再注册。
    // 以后要恢复，就在这里加回 `#[cfg(feature = "qoder")] { push(CN); push(INTL); }`。
    //
    // 千问办公与 Qoder 是同一套协议栈，实现共用 `qoder` 模块（见
    // `qoder/endpoints.rs` 的模块头）；两版同样是两个 provider、两个实例。
    //
    // 2026-12-09：只注册**国内版**（`qwenwork`）。国际版（`qwenwork-intl`）
    // 按用户要求下线 —— 这里不再 push，`pack.json` 条目与 quota 分支一并去掉。
    // `Site::QwenworkIntl` 枚举变体**保留**：`provider_id()` 是落盘契约，
    // 存量账号记录里可能还写着 `qwenwork-intl`，删掉变体会让那些账号在
    // `from_provider_id` 上取不到站点（读不出来比读出来但没有界面更糟）。
    #[cfg(feature = "qwenwork")]
    {
        list.push(Box::new(qoder::QWENWORK_CN));
    }

    #[cfg(feature = "raccoon")]
    list.push(Box::new(raccoon::RaccoonProvider));

    #[cfg(feature = "atomcode")]
    list.push(Box::new(atomcode::AtomcodeProvider));

    // AutoClaw 的两个地区是两个 provider、两个实例（同一份实现按地区参数化）；
    // 2026-12-02 起只保留国内版（`autoclaw-intl` 已下线）。
    #[cfg(feature = "autoclaw")]
    {
        list.push(Box::new(autoclaw::AutoClawProvider::CN));
    }

    #[cfg(feature = "officeace")]
    list.push(Box::new(officeace::OfficeAceProvider));

    // ZCode 已于 2026-12-09 从本插件移除（用户不用；要 ZCode 请直接装上游
    // `ProvidersPlugin/Agent2Providers` 的 zcode 插件）。移除原因与迁移细节：
    // 那三个 Anthropic 通用转换文件实际被 minimax 使用，已搬到
    // `providers/anthropic/`；`quota/zcode.rs` 与 `quota.rs` 的 `"zcode"` 分支
    // 一并删除。**不要为了"恢复"而只把目录放回来** —— 还要恢复 feature、
    // pack.json 条目与 quota 分支三处。

    // WorkBuddy 的两个地区同样是两个 provider、两个实例
    #[cfg(feature = "workbuddy")]
    {
        list.push(Box::new(workbuddy::WorkBuddyProvider::CN));
        list.push(Box::new(workbuddy::WorkBuddyProvider::INTL));
    }

    #[cfg(feature = "trae")]
    list.push(Box::new(trae::adapter::TraeProvider));

    #[cfg(feature = "catpaw")]
    list.push(Box::new(catpaw::adapter::CatPawProvider));

    // Accio 的两个地区是两个 provider、两个实例（同一份实现按地区参数化）；
    // 2026-12-02 起只保留国内版（国际版 `accio` 已下线）。
    #[cfg(feature = "accio")]
    {
        list.push(Box::new(accio::adapter::ACCIO_CN));
    }

    #[cfg(feature = "codearts")]
    list.push(Box::new(codearts::adapter::CODEARTS));

    #[cfg(feature = "astudio")]
    list.push(Box::new(astudio::AStudioProvider));

    // 本地新增（非上游）
    #[cfg(feature = "minimax")]
    list.push(Box::new(minimax::MiniMaxProvider));
    #[cfg(feature = "quwork")]
    list.push(Box::new(quwork::QuWorkProvider));
    #[cfg(feature = "dumate")]
    list.push(Box::new(dumate::DumateProvider));

    list
}
