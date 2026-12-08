//! WorkBuddy 的**地区身份**（国内版 / 国际版是两家 provider）。
//!
//! ── 实现已整体搬到提供商插件 ─────────────────────────────────
//! 端点 / 客户端版本 / 伪装头、出站请求体归一（角色 / tool_choice /
//! 前缀缓存键 / tool 配对）、token 续期、`/v3/config` 目录刷新、每日活跃
//! 保活、成长任务树（任务 / 开学季 / 猫猫旅行）、环境变量旁路 —— 全是
//! 「怎么伪装成官方客户端打上游」的知识，按项目的风险隔离要求不留在本仓库。
//!
//! 网关这边只留**身份**：地区 ↔ provider id ↔ `ProviderKind` 的互查、展示名、
//! 模型清单的缓存槽键，以及版本 id 的归一（`cn` / `intl` 是**落盘契约**：
//! 存量账号记录里的 `edition` 字段就是这两个值）。
//!
//! ── 为什么两个地区是两家 provider ───────────────────────────
//! 与 Cline 的两个额度池、AutoClaw / Accio / ZCode 的两个地区同一思路：把地区
//! 做成「账号上的 `edition` 字段」会让目录只有一份（两个地区互相覆盖，issue
//! #74）、模型命名空间只有一套（同名模型无法区分，issue #89）、转发选路也不含
//! 地区（请求可能落到另一个地区的账号上）。按两家建模之后，目录、缓存槽、
//! 刷新排期、模型规则、别名、账号队列、报表全都按 provider id 自动分开。
//!
//! ── provider id 与落盘契约 ──────────────────────────────────
//! 国内版**必须**保持 `"workbuddy"`：它是存量账号里的落盘契约，改名会让那些
//! 账号升级后变成「未知 provider」而静默消失。它同时是 `DEFAULT_PROVIDER_ID`
//! （历史数据都来自单上游时代）。
//! 国际版用新 id `"workbuddy-intl"`，存量国际版账号由启动迁移原地归位。
//!
//! ── 硬约束 ──────────────────────────────────────────────────
//! release 是 `panic=abort`：本文件零 unwrap/expect/panic。

use crate::server::core::endpoints::{resolve_edition, EditionInfo};
use crate::server::core::providers::{kind_id, ProviderKind};

/// 国际版在 **provider 字段**上被允许的别名写法（落盘前一律换成规范 id）。
///
/// 与 `core::endpoints::INTL_ALIASES` 不同：那张表是 `edition` 字段的宽松
/// 口径（`ai` / `en` / `global` 都算，因为那是客户端自己写的值）；本表只收
/// **能当 provider id 用**的写法，即同类工具（magpie / OpenCode）实际导出过
/// 的那两个。宽表用在 provider 字段上，会把拼错的 id 静默解释成国际版。
const PROVIDER_ALIASES: &[&str] = &["workbuddy-ai", "workbuddyai"];

/// WorkBuddy 的地区。
///
/// 顺序 = 注册表顺序（国内版在前）：`ALL` 的遍历顺序决定界面上两家的先后。
/// 国内版在前是因为它是存量账号的归属。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum Region {
    /// 国内版（provider id 是 `workbuddy`）
    #[default]
    Cn,
    /// 国际版（provider id 是 `workbuddy-intl`）
    Intl,
}

impl Region {
    /// 两个地区（注册表顺序：国内版在前）
    pub const ALL: [Region; 2] = [Region::Cn, Region::Intl];

    /// 本地区对应哪个 provider kind（地区 → 身份的**唯一**映射）
    pub fn kind(self) -> ProviderKind {
        match self {
            Self::Cn => ProviderKind::WorkBuddy,
            Self::Intl => ProviderKind::WorkBuddyIntl,
        }
    }

    /// 本地区的 provider id（`"workbuddy"` / `"workbuddy-intl"`）
    pub fn provider_id(self) -> &'static str {
        kind_id(self.kind())
    }

    /// provider id → 地区（`workbuddy` 系之外的 id 返回 None）
    pub fn from_provider_id(provider_id: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|region| region.provider_id() == provider_id)
    }

    /// 这个 kind 是不是 workbuddy 系（两家都算）—— 判据只在这里写一份
    pub fn from_kind(kind: ProviderKind) -> Option<Self> {
        Self::ALL.into_iter().find(|region| region.kind() == kind)
    }

    /// 展示名（界面上跟在 `WorkBuddy` 后面的那一段）
    pub fn label(self) -> &'static str {
        match self {
            Self::Cn => "国内版",
            Self::Intl => "国际版",
        }
    }

    /// 本地区的版本标识（落盘值 + 展示名）。
    ///
    /// 只有这两个字段 —— 端点 / 前缀 / platform / 客户端身份全在插件里，
    /// 网关不再持有（见 `core::endpoints` 的模块头）。
    pub fn edition(self) -> &'static EditionInfo {
        resolve_edition(Some(self.id()))
    }

    /// 本地区的版本 id（`"cn"` / `"intl"`；落盘契约，别改）
    pub fn id(self) -> &'static str {
        match self {
            Self::Cn => "cn",
            Self::Intl => "intl",
        }
    }

    /// 本地区模型清单的**持久化缓存槽**（`catalog_cache` 的键）。
    ///
    /// 一个地区一槽是拆分的要害：拆家前两个地区共用一槽，谁刷谁覆盖
    /// （issue #74）。
    pub fn catalog_scope(self) -> &'static str {
        match self {
            Self::Cn => crate::server::core::providers::catalog_cache::SCOPE_WORKBUDDY,
            Self::Intl => crate::server::core::providers::catalog_cache::SCOPE_WORKBUDDY_INTL,
        }
    }

    /// 把版本 id 归一成地区（接受 `cn` / `intl` 及常见别名，未知值回落国内版）
    /// —— 别名表在 `resolve_edition` 里，别处不要另写一份。
    ///
    /// 判据取归一后的 **id 字符串**而不是「返回的引用是不是同一个」：
    /// `resolve_edition` 返回的 `&'static` 来自 `const` 提升，两次调用是否
    /// 落在同一个地址**不是**语言保证（指针比较会时对时错）。
    pub fn from_edition_id(value: Option<&str>) -> Self {
        let id = resolve_edition(value).id;
        Self::ALL
            .into_iter()
            .find(|region| region.id() == id)
            .unwrap_or(Self::Cn)
    }

    /// provider 字段写成国际版的别名（`workbuddy-ai` / `workbuddyai` …）时归国际版。
    ///
    /// ── 为什么需要这一条（不是「顺手多认几个字」）──────────────
    /// 别名表本来就存在（`resolve_edition`），但它的**唯一消费方**是 `edition`
    /// 字段。于是同一份记录里出现两种口径：`edition: "workbuddy-ai"` 认得出
    /// 国际版，`provider: "workbuddy-ai"` 却因为不在注册表里被整条拒掉
    /// （「未知的提供商 id」）。同类工具（magpie / OpenCode）正是用
    /// `workbuddy-ai` 当 provider id 导出的 —— 用户从那侧搬账号过来，撞上的
    /// 是一条自相矛盾的校验。
    ///
    /// 返回 `Some` 只表示「这个写法声称自己是某一家」，**不表示它已在注册表
    /// 里**：调用方落盘时仍必须写 `Region::provider_id()` 的规范 id
    /// （`workbuddy` / `workbuddy-intl`），否则存量迁移与报表按 id 聚合会漏。
    pub fn from_provider_alias(value: &str) -> Option<Self> {
        let lowered = value.trim().to_lowercase();
        if lowered.is_empty() {
            return None;
        }
        // 规范 id 优先：`workbuddy` 同时也是 `edition` 别名表里的一个词，
        // 让它先走注册表，归属才是「权威」而不是「别名」。
        if let Some(region) = Self::from_provider_id(&lowered) {
            return Some(region);
        }
        // 只认 **workbuddy 自己的** 别名写法。`ai` / `global` / `en` 这些
        // 宽泛词在 `edition` 字段里认（那是客户端自己写的值），在 provider
        // 字段里不认 —— 否则一个拼错的 provider id（`"ai"`）会被静默解释成
        // 国际版，而「未知 id 必须报错」本来就是为了让错的那条记录显形。
        PROVIDER_ALIASES
            .contains(&lowered.as_str())
            .then_some(Self::Intl)
    }

    /// 按登录态里的 `domain` 反查地区；认不出时 `None`（**不**回落国内版）。
    ///
    /// ── 判据为什么是按后缀匹配的域名，而不是端点常量 ────────────
    /// 这里只回答「这个域名属于哪一家」，不做任何端点 / 前缀 / 客户端的
    /// 推导 —— 那套知识在插件里。域名后缀是**账号归属的公开特征**：国内
    /// 站群在 `codebuddy.cn` / `tencent.com` / `qq.com` 下，国际站在
    /// `workbuddy.ai` 下（与 magpie 的 `otherSite` 同一组后缀）。
    ///
    /// 云托管企业（`<企业>.sso.copilot.tencent.com` 等）落在国内站群里，
    /// 会被判成 `Cn` —— 这是对的：企业版是**国内 build 的一种部署**，不是
    /// 另一个地区。
    ///
    /// 返回 `None` 而不是 `Cn` 是刻意的：调用方拿它做「跨地区误导入」的
    /// 判定，把未知域名猜成国内版会制造出一条假的归属断言（原本没有依据的
    /// 记录被扣上「这是国内版」的帽子）。
    pub fn from_domain(domain: &str) -> Option<Self> {
        // 登录态里 `domain` 见过三种形态：裸 host、带端口的 host、完整 URL。
        // 统一取 host 部分再比后缀，避免 `https://www.workbuddy.ai/profile`
        // 这种值被判成「未知域名」而白白丢掉一条归属线索。
        let raw = domain.trim().to_lowercase();
        if raw.is_empty() {
            return None;
        }
        let after_scheme = raw.split_once("://").map_or(raw.as_str(), |(_, rest)| rest);
        let host = after_scheme
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap_or("")
            .trim_end_matches('.');
        if host.is_empty() {
            return None;
        }
        // 整段后缀匹配：`notworkbuddy.ai` 不是 `workbuddy.ai` 的子域
        let under = |suffix: &str| host == suffix || host.ends_with(&format!(".{suffix}"));
        if under("workbuddy.ai") {
            return Some(Self::Intl);
        }
        // 国内站群：`workbuddy.cn`（管理站，API Key 在这里签发）、`codebuddy.cn`
        // （客户端 / 扩展）、`tencent.com` 与 `qq.com`（云托管企业域，形如
        // `<企业>.sso.copilot.tencent.com` / `<企业>.copilot.qq.com`）。
        if under("workbuddy.cn")
            || under("codebuddy.cn")
            || under("tencent.com")
            || under("qq.com")
        {
            return Some(Self::Cn);
        }
        None
    }
}

/// 这个 provider id 是不是 **workbuddy 系**（国内版 / 国际版都算）。
///
/// 判据只在这里写一份。**什么时候该用它**：两家共用同一套账号 schema
/// （`uid` 身份 + `edition` / `endpoint` / `prefixPath` / `platform` 与
/// accessToken/refreshToken 凭证形态），因此凡是「按 schema 分派」的地方
/// （账号导入导出的字段归一、身份提取、凭证形状判定）都必须把它当成一家 ——
/// 写成 `provider == kind_id(ProviderKind::WorkBuddy)` 会让国际版掉进
/// 「别家」那一支（导入时字段被清空、导出的账号认不出身份）。
///
/// **什么时候不该用它**：任何需要区分地区的地方（目录、缓存槽、账号队列、
/// 模型规则、报表）—— 那些地方用 `Region` 本身或 provider id。
pub fn is_workbuddy_family(provider_id: &str) -> bool {
    Region::from_provider_id(provider_id).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 地区 ↔ provider id ↔ kind 必须双射（落盘契约）。
    #[test]
    fn region_and_provider_id_are_bijective() {
        for region in Region::ALL {
            assert_eq!(Some(region), Region::from_provider_id(region.provider_id()));
            assert_eq!(Some(region), Region::from_kind(region.kind()));
        }
        assert_eq!(None, Region::from_provider_id("zcode"));
    }

    /// 版本 id 的归一必须稳定：存量账号记录里的 `edition` 是 `cn` / `intl`，
    /// 未知值（含缺失）回落国内版 —— 那是历史数据的归属。
    #[test]
    fn edition_ids_normalize_stably() {
        assert_eq!(Region::Cn, Region::from_edition_id(Some("cn")));
        assert_eq!(Region::Intl, Region::from_edition_id(Some("intl")));
        assert_eq!(Region::Cn, Region::from_edition_id(None));
        assert_eq!(Region::Cn, Region::from_edition_id(Some("mars")));
        // 别名：同类工具（magpie / OpenCode）用 `workbuddy-ai` 当 provider id
        assert_eq!(Region::Intl, Region::from_edition_id(Some("workbuddy-ai")));
        assert_eq!(Region::Intl, Region::from_edition_id(Some("WorkBuddy-AI")));
    }

    /// provider 字段的别名写法：认国际版别名，但落盘必须回到规范 id。
    #[test]
    fn provider_aliases_resolve_to_canonical_regions() {
        // 规范 id 原样返回（权威归属，不走别名表）
        assert_eq!(Some(Region::Cn), Region::from_provider_alias("workbuddy"));
        assert_eq!(Some(Region::Intl), Region::from_provider_alias("workbuddy-intl"));
        // 国际版别名
        assert_eq!(Some(Region::Intl), Region::from_provider_alias("workbuddy-ai"));
        assert_eq!(Some(Region::Intl), Region::from_provider_alias(" WorkBuddyAI "));
        // 认不出的不猜（调用方据此报「未知提供商」）
        assert_eq!(None, Region::from_provider_alias("workbudy"));
        assert_eq!(None, Region::from_provider_alias(""));
        // 宽泛词在 provider 字段上**不认**：`ai` / `global` / `en` 只属于
        // `edition` 字段（客户端自己写的值）。放这里会把拼错的 id 静默收下。
        for loose in ["ai", "global", "en", "international"] {
            assert_eq!(
                None,
                Region::from_provider_alias(loose),
                "`{loose}` 不是 provider id 写法，不能被静默收下"
            );
        }
        // 别名两侧的落盘值必须是规范 id，否则报表按 id 聚合会漏
        for alias in ["workbuddy-ai", "WorkBuddyAI"] {
            assert_eq!(
                "workbuddy-intl",
                Region::from_provider_alias(alias).map(|r| r.provider_id()).unwrap_or(""),
                "别名 {alias} 必须落到规范 id"
            );
        }
    }

    /// 按登录态域名反查地区：只认公开后缀，认不出返回 None（**不**猜国内版）。
    #[test]
    fn domains_map_to_regions_without_guessing() {
        assert_eq!(Some(Region::Intl), Region::from_domain("www.workbuddy.ai"));
        assert_eq!(Some(Region::Intl), Region::from_domain("https://www.workbuddy.ai/profile"));
        assert_eq!(Some(Region::Cn), Region::from_domain("www.codebuddy.cn"));
        assert_eq!(Some(Region::Cn), Region::from_domain("copilot.tencent.com"));
        // 管理站（API Key 签发页）也属国内站群
        assert_eq!(Some(Region::Cn), Region::from_domain("www.workbuddy.cn"));
        // 云托管企业落在国内站群里 —— 企业版是国内 build 的一种部署，不是另一地区
        assert_eq!(Some(Region::Cn), Region::from_domain("acme.sso.copilot.tencent.com"));
        assert_eq!(Some(Region::Cn), Region::from_domain("acme.copilot.qq.com"));
        // 认不出：不给假归属
        assert_eq!(None, Region::from_domain(""));
        assert_eq!(None, Region::from_domain("example.com"));
        // 后缀必须整段匹配：`notworkbuddy.ai` 不是 `workbuddy.ai`
        assert_eq!(None, Region::from_domain("notworkbuddy.ai"));
        assert_eq!(None, Region::from_domain("evil-copilot.tencent.com.evil.io"));
    }
}
