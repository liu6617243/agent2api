//! 内核发布资产：文件名、版本、校验值。
//!
//! ── 两条来源，一条覆盖另一条（2026-12-15 改）───────────────
//! ① **静态基线**（本文件下方的 `BASELINE` 表）：版本号 + 六个平台的文件名与
//!    压缩包/二进制 sha256。它保证「没有任何网络时也能装一个已知可用的版本」，
//!    也是上游 API 不可用时的兜底。
//! ② **上游最新版**（`refresh` 拉 `api.github.com/.../releases/latest`）：拿到
//!    最新 tag 与每个 asset 的 `digest`（`sha256:…`），覆盖基线。
//!
//! ── 为什么必须是「动态 + 基线」而不是纯动态 ─────────────────
//! 内核下载走的是 **GitHub 加速镜像**（见 `download::egress_candidates`），镜像
//! 只代理 `github.com` 的下载地址；`api.github.com` 不在镜像白名单里，所以
//! **查版本这一步只能走直连**。国内网络下直连经常拿不到结果 —— 那时必须有
//! 基线顶上，否则「下载内核」会在第一步就失败。
//!
//! 反过来，只有基线又会让版本号永远停在某个时间点（2026-12-15 用户的诉求：
//! 「mihomo 更新了，你这里还是 v1.19.34」）。所以：**能查到就用最新的，查不到
//! 就用基线，两者都不影响已装内核的运行**。
//!
//! ── 校验强度（诚实说明取舍）────────────────────────────────
//! 上游 release **不提供** checksums 文件，但 GitHub API 的 asset 带
//! `digest` 字段（`sha256:<hex>`），它覆盖的是**压缩包**。因此：
//!   - 走上游最新版时：校验压缩包 sha256（来自 API digest），解压后再做
//!     可执行文件结构校验（`layout::verify_binary` 的魔数判断）。
//!   - 走基线时：压缩包 + 解压后的二进制**两者都比对**（基线里两把哈希都有）。
//! 前者少了「解压后逐字节比对」这一层 —— 官方没给解压后的哈希，拿不到就只能
//! 少这一层。压缩包完整性 + 可执行文件结构校验仍然把「下载到别的东西」挡住了。

use std::sync::RwLock;

use serde_json::Value;

/// 静态基线版本：上游查询不可用时的兜底，也是「没网也能装」的那一版。
///
/// 2026-12-05 由 `v1.19.32` 升到 `v1.19.34`；2026-12-15 上游出到 v1.19.35 后
/// 改成「跟随上游」，本常量只作为兜底基线保留（不再决定「能不能更新」）。
pub(super) const BASELINE_VERSION: &str = "v1.19.34";

/// 一个平台的发布资产。
pub(super) struct Asset {
    /// 资产文件名（形如 `mihomo-windows-amd64-v1.19.34.zip`）
    pub name: &'static str,
    /// 压缩包 sha256（基线里的值；动态版本用上游 digest 覆盖）
    pub archive_sha256: &'static str,
    /// 解压后二进制 sha256（**只有基线有**；动态版本为 None）
    pub binary_sha256: Option<&'static str>,
}

/// 当前平台的基线资产（名字 + 两把 sha256）。
pub(super) fn baseline() -> Option<Asset> {
    let (name, archive_sha256, binary_sha256) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => (
            "mihomo-windows-amd64-v1.19.34.zip",
            "f6b855de8722781caea62686f0301f89625fc558d48c1103ffdd98dad7f7f488",
            "3252ed9449c0e904fd07452b18366b90da77e14a5696e567de11d7839d6cf4b6",
        ),
        ("windows", "aarch64") => (
            "mihomo-windows-arm64-v1.19.34.zip",
            "076cb04a21377675bcf009b8d1dd83006ce2464aa537e37bce1faf6d3504f554",
            "aaec9e412c6dc5103bec026c697c9447e6001a55e0151e2cce0419837d357ce5",
        ),
        ("macos", "x86_64") => (
            "mihomo-darwin-amd64-v1.19.34.gz",
            "089b033be801ff365b6558851115238b443b237433aa0841bc3fa41ad75a3927",
            "47e7907accf265c611d7a16ff1e922b25c080bb18f42de7d51f6714ac52065f9",
        ),
        ("macos", "aarch64") => (
            "mihomo-darwin-arm64-v1.19.34.gz",
            "1a7a20eca63fbbaec90137717465bfde488d0db2a3a79b8fadebf9b2545b6e4c",
            "a55a9073f9b7b1fa596a82c034d2dae3407ec34732102b6e42c5513ce3033f34",
        ),
        ("linux", "x86_64") => (
            "mihomo-linux-amd64-v1.19.34.gz",
            "223fab877e5795ce780ba39902e5f0b1113c1256ae244a7160f1165e017e9ccc",
            "0a68807c7c93963bb66d07717fe0f3ac3945b422b525f8a1e19438d278d7ae11",
        ),
        ("linux", "aarch64") => (
            "mihomo-linux-arm64-v1.19.34.gz",
            "daaf78a6240a282cdfd75bcbf98fe321f6bd52765cc29e79f344191198f0b50f",
            "022da41e03ce70641a2f50c485b4f69ade8f1c7aeeece2cf1ec45c614a029441",
        ),
        _ => return None,
    };
    Some(Asset { name, archive_sha256, binary_sha256: Some(binary_sha256) })
}

/// 当前生效的发布信息（`assets::current()` 的返回）。
///
/// 版本与文件名都是 `String`：动态来源是运行期从上游 JSON 里读出来的，不再是
/// `&'static str`。
#[derive(Clone, Debug)]
pub struct Release {
    /// 版本 tag（形如 `v1.19.35`，含 `v` 前缀，与上游 tag 逐字一致）
    pub version: String,
    /// 当前平台的资产文件名
    pub name: String,
    /// 压缩包 sha256（小写 hex，无 `sha256:` 前缀）
    pub archive_sha256: String,
    /// 解压后二进制 sha256；**只有基线有**，动态来源为 None
    pub binary_sha256: Option<String>,
    /// true = 来自上游 API 的实时查询；false = 静态基线兜底
    pub from_upstream: bool,
}

impl Release {
    /// 下载地址（GitHub Release 原始地址；镜像前缀由 download 层加）
    pub fn download_url(&self) -> String {
        format!(
            "https://github.com/MetaCubeX/mihomo/releases/download/{}/{}",
            self.version, self.name
        )
    }

    /// Release 页面地址（界面「打不开下载？」那个链接）
    pub fn release_url(&self) -> String {
        format!("https://github.com/MetaCubeX/mihomo/releases/tag/{}", self.version)
    }
}

/// 上游查到的版本（进程级缓存，`refresh` 写入）。
///
/// 用 `RwLock<Option<Release>>` 而不是异步锁：读侧（`current`）在下载、状态
/// 快照、安装等多条同步路径上被调用，不能是 `async`。
static UPSTREAM: RwLock<Option<Release>> = RwLock::new(None);

/// 最近一次查上游失败的原因（界面据此说明「为什么还显示旧版本」）。
static REFRESH_ERROR: RwLock<Option<String>> = RwLock::new(None);

/// 当前生效的发布信息：有上游结果就用它，否则退回基线。
///
/// 不支持的平台返回 None（界面提示「暂不支持的平台」）。
pub fn current() -> Option<Release> {
    if let Ok(guard) = UPSTREAM.read() {
        if let Some(release) = guard.as_ref() {
            return Some(release.clone());
        }
    }
    baseline().map(|asset| Release {
        version: BASELINE_VERSION.to_string(),
        name: asset.name.to_string(),
        archive_sha256: asset.archive_sha256.to_string(),
        binary_sha256: asset.binary_sha256.map(str::to_string),
        from_upstream: false,
    })
}

/// 上游查询是否已经成功过（界面据此区分「还没查」「查过了」）。
pub fn upstream_known() -> bool {
    UPSTREAM.read().map(|guard| guard.is_some()).unwrap_or(false)
}

/// 最近一次上游查询的失败原因（成功时为 None）。
pub fn refresh_error() -> Option<String> {
    REFRESH_ERROR.read().ok().and_then(|guard| guard.clone())
}

/// 上游最新版是否比「基线」新（用于界面提示「可更新到 X」的可用性判断）。
pub fn upstream_version() -> Option<String> {
    UPSTREAM.read().ok().and_then(|guard| guard.as_ref().map(|release| release.version.clone()))
}

/// 清空上游结果（测试用；也用于「用户手动导入后重新查」这类场景）。
#[cfg(test)]
pub(super) fn reset_upstream() {
    if let Ok(mut guard) = UPSTREAM.write() {
        *guard = None;
    }
    if let Ok(mut guard) = REFRESH_ERROR.write() {
        *guard = None;
    }
}

/// 查询上游最新 release，成功后覆盖进程级缓存。
///
/// ── 为什么这一步走**直连**而不是镜像 ─────────────────────────
/// 镜像只代理 `github.com` 的下载地址（见 `download::MIRROR_PREFIXES`），
/// `api.github.com` 不在其覆盖范围。直连失败也不致命：调用方保留基线，
/// 内核照常可装，只是版本停在基线。
///
/// ── 为什么还接受 `GITHUB_TOKEN` ─────────────────────────────
/// 30 req/min 的匿名限额对单人够用，但 CI / 多开场景容易撞 403。有令牌就带上，
/// 没有也能跑（与插件目录抓取同一取向）。
pub async fn refresh() -> Result<Release, String> {
    // 失败原因**统一在这里收口**：内层有好几条 early-return（没有版本号 /
    // 没有资产列表 / 平台不支持 / 没有带 digest 的资产），逐条去 set 一遍迟早
    // 漏一条 —— 漏掉的那条在界面上就是「查不到新版本」但不给理由。
    let result = refresh_inner().await;
    match &result {
        Ok(_) => set_refresh_error(None),
        Err(error) => set_refresh_error(Some(error.clone())),
    }
    result
}

async fn refresh_inner() -> Result<Release, String> {
    let url = "https://api.github.com/repos/MetaCubeX/mihomo/releases/latest";
    let value = fetch_json(url).await?;
    let version = value
        .get("tag_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .ok_or_else(|| "上游没有返回版本号".to_string())?;
    let assets = value
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| "上游没有返回资产列表".to_string())?;
    // 平台 → 文件名前缀：上游同一平台有多份产物（go120 / go123 / compatible /
    // v2 / v3 …），我们固定取**不带后缀的默认构建**，与基线表里那几个名字同形。
    let name_prefix = platform_asset_prefix()
        .ok_or_else(|| "当前平台暂不支持代理内核（官方没有这一平台的预编译产物）".to_string())?;
    let wanted = format!("{name_prefix}-{version}");
    let mut found: Option<(String, String)> = None;
    for asset in assets {
        let Some(name) = asset.get("name").and_then(Value::as_str) else { continue };
        if name != format!("{wanted}.zip") && name != format!("{wanted}.gz") {
            continue;
        }
        // `digest` 形如 `sha256:802bfe…`；没有它就无法校验，宁可不用这个版本
        let Some(digest) = asset.get("digest").and_then(Value::as_str) else {
            continue;
        };
        let Some(hex) = digest.strip_prefix("sha256:") else { continue };
        if hex.len() != 64 || !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
            continue;
        }
        found = Some((name.to_string(), hex.to_ascii_lowercase()));
        break;
    }
    let Some((name, hash)) = found else {
        return Err(format!(
            "上游 {version} 没有当前平台的资产（或缺 sha256 摘要），继续使用基线 {BASELINE_VERSION}"
        ));
    };
    let release = Release {
        version: version.to_string(),
        name,
        archive_sha256: hash,
        // 上游不给解压后的哈希，这一层只能跳过（取舍见模块头）
        binary_sha256: None,
        from_upstream: true,
    };
    if let Ok(mut guard) = UPSTREAM.write() {
        *guard = Some(release.clone());
    }
    Ok(release)
}

fn set_refresh_error(error: Option<String>) {
    if let Ok(mut guard) = REFRESH_ERROR.write() {
        *guard = error;
    }
}

/// 当前平台的资产名前缀（与基线表里的文件名去版本后缀后逐字一致）。
fn platform_asset_prefix() -> Option<&'static str> {
    Some(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "mihomo-windows-amd64",
        ("windows", "aarch64") => "mihomo-windows-arm64",
        ("macos", "x86_64") => "mihomo-darwin-amd64",
        ("macos", "aarch64") => "mihomo-darwin-arm64",
        ("linux", "x86_64") => "mihomo-linux-amd64",
        ("linux", "aarch64") => "mihomo-linux-arm64",
        _ => return None,
    })
}

/// 拉一个公共 JSON（直连、带短超时）。
///
/// 不复用 `plugin_host::third_party::net::fetch_public_json`：那个模块是插件
/// 目录抓取专用的（额外做了 UA 伪装、错误体解析、网站白名单），内核这里只需要
/// 「GET 一个 JSON」。依赖越少，这条路径越不容易被别的模块改动带崩。
async fn fetch_json(url: &str) -> Result<Value, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|error| format!("无法创建 HTTP 客户端: {error}"))?;
    let mut request = client
        .get(url)
        .header("User-Agent", "Agent2API-kernel-refresh")
        .header("Accept", "application/vnd.github+json");
    if let Ok(token) = std::env::var("GITHUB_TOKEN") {
        let token = token.trim();
        if !token.is_empty() {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("无法连接 GitHub API: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("GitHub API 返回 HTTP {}", response.status().as_u16()));
    }
    response
        .json::<Value>()
        .await
        .map_err(|_| "GitHub API 返回的不是合法 JSON".to_string())
}

/// Release 页面地址（界面「打不开下载？」那个链接）。
pub fn release_url() -> String {
    current()
        .map(|release| release.release_url())
        .unwrap_or_else(|| {
            format!(
                "https://github.com/MetaCubeX/mihomo/releases/tag/{}",
                BASELINE_VERSION
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 这几条测试都动进程级的 `UPSTREAM` / `REFRESH_ERROR`，并行跑会互相踩
    /// （A 刚写入、B 的 reset 就清掉了）。串行锁：测试默认多线程，不加必 flake。
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 基线表必须覆盖当前平台，否则「没网也能装」这条兜底就是空的。
    #[test]
    fn baseline_covers_current_platform() {
        let _guard = serial();
        let asset = baseline();
        if platform_asset_prefix().is_some() {
            let asset = asset.expect("当前平台应有基线资产");
            assert!(asset.name.ends_with(".zip") || asset.name.ends_with(".gz"));
            assert_eq!(asset.archive_sha256.len(), 64);
            assert!(asset.binary_sha256.is_some_and(|hash| hash.len() == 64));
        } else {
            assert!(asset.is_none(), "不支持的平台不该有基线资产");
        }
    }

    /// 文件名前缀必须与基线里的名字对得上 —— 动态查询按前缀拼名字，
    /// 前缀写错的表现是「上游明明有，我们却报没有当前平台资产」。
    #[test]
    fn asset_prefix_matches_baseline_name() {
        let _guard = serial();
        let (Some(prefix), Some(asset)) = (platform_asset_prefix(), baseline()) else {
            return;
        };
        assert!(
            asset.name.starts_with(prefix),
            "前缀 {prefix} 与基线文件名 {} 对不上",
            asset.name
        );
    }

    /// 没有上游结果时 `current()` 必须给出基线，且标记来源。
    #[test]
    fn current_falls_back_to_baseline() {
        let _guard = serial();
        reset_upstream();
        let release = current().expect("应有兜底");
        assert!(!release.from_upstream);
        assert_eq!(release.version, BASELINE_VERSION);
        assert!(release.binary_sha256.is_some());
        assert!(release.download_url().contains(BASELINE_VERSION));
    }

    /// 有上游结果时 `current()` 必须覆盖基线 —— 这是「跟随官方更新」的全部实现。
    /// 覆盖后：版本、文件名、下载地址、压缩包哈希都要来自上游，且**不再**带
    /// 解压后二进制的哈希（上游不给，layout 那一层据此跳过逐字节比对）。
    #[test]
    fn upstream_overrides_baseline() {
        let _guard = serial();
        reset_upstream();
        let upstream = Release {
            version: "v9.9.9".to_string(),
            name: "mihomo-windows-amd64-v9.9.9.zip".to_string(),
            archive_sha256: "a".repeat(64),
            binary_sha256: None,
            from_upstream: true,
        };
        if let Ok(mut guard) = UPSTREAM.write() {
            *guard = Some(upstream);
        }
        let release = current().expect("应有上游结果");
        assert!(release.from_upstream);
        assert_eq!(release.version, "v9.9.9");
        assert_eq!(release.name, "mihomo-windows-amd64-v9.9.9.zip");
        assert_eq!(release.download_url(), "https://github.com/MetaCubeX/mihomo/releases/download/v9.9.9/mihomo-windows-amd64-v9.9.9.zip");
        assert!(release.release_url().ends_with("/tag/v9.9.9"));
        assert_eq!(release.archive_sha256, "a".repeat(64));
        assert!(release.binary_sha256.is_none(), "上游不给解压后哈希，必须留空");
        reset_upstream();
    }

    /// `upstream_known()` / `upstream_version()` 是界面判断「查到了没有」的依据，
    /// 清空后必须都回到「没查到」——否则启动那一刻会误报「已是最新」。
    #[test]
    fn upstream_state_reports_truthfully() {
        let _guard = serial();
        reset_upstream();
        assert!(!upstream_known());
        assert!(upstream_version().is_none());
        if let Ok(mut guard) = UPSTREAM.write() {
            *guard = Some(Release {
                version: "v9.9.9".to_string(),
                name: "x.zip".to_string(),
                archive_sha256: "b".repeat(64),
                binary_sha256: None,
                from_upstream: true,
            });
        }
        assert!(upstream_known());
        assert_eq!(upstream_version().as_deref(), Some("v9.9.9"));
        reset_upstream();
        assert!(!upstream_known());
    }
}