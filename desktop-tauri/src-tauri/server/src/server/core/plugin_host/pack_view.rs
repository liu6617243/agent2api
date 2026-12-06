//! 已安装插件的界面摘要、图标与静态页面路径。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use agent2api_provider_protocol as proto;
use base64::Engine;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::install::{plugins_dir, PackRegistry};

const PACK_DISK_CACHE_CAP: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified_ns: Option<u128>,
}

struct CachedPackDisk {
    pack_json_stamp: Option<FileStamp>,
    wasm_json_stamp: Option<FileStamp>,
    host_json_stamp: Option<FileStamp>,
    icon_path: Option<PathBuf>,
    icon_stamp: Option<FileStamp>,
    manifest: Result<proto::PackManifest, String>,
    description: Option<String>,
    provider_category: super::ProviderCategory,
    compatibility_error: Option<String>,
    icon: Option<String>,
    wasm_origins: Vec<String>,
    wasm_requires: Vec<String>,
}

fn pack_disk_cache() -> &'static Mutex<HashMap<PathBuf, Arc<CachedPackDisk>>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<CachedPackDisk>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos());
    Some(FileStamp {
        len: meta.len(),
        modified_ns,
    })
}

pub(super) fn clear_cache() {
    if let Ok(mut guard) = pack_disk_cache().lock() {
        guard.clear();
    }
}

fn cached_pack_disk(dir: &Path) -> Arc<CachedPackDisk> {
    let pack_json_path = dir.join("pack.json");
    let pack_json_stamp = file_stamp(&pack_json_path);
    let wasm_json_stamp = file_stamp(&dir.join("wasm.json"));
    let host_json_stamp = file_stamp(&dir.join("host.json"));
    let cached = pack_disk_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(dir)
        .cloned();
    if let Some(entry) = cached {
        if entry.pack_json_stamp == pack_json_stamp
            && entry.wasm_json_stamp == wasm_json_stamp
            && entry.host_json_stamp == host_json_stamp
            && entry.icon_path.as_deref().and_then(file_stamp) == entry.icon_stamp
        {
            return entry;
        }
    }

    let text_result = std::fs::read_to_string(&pack_json_path)
        .map_err(|e| format!("读不到 pack.json（{}）: {e}", pack_json_path.display()));
    let (manifest, description, provider_category) = match text_result {
        Ok(text) => {
            let manifest = serde_json::from_str::<proto::PackManifest>(&text)
                .map_err(|e| format!("pack.json 不是合法 JSON: {e}"));
            let raw = serde_json::from_str::<serde_json::Value>(&text).ok();
            let description = raw
                .as_ref()
                .and_then(|value| value["description"].as_str())
                .map(str::to_string);
            let provider_category = raw
                .as_ref()
                .and_then(|value| value.get("provider_category").cloned())
                .and_then(|value| serde_json::from_value(value).ok())
                .unwrap_or_default();
            (manifest, description, provider_category)
        }
        Err(error) => (Err(error), None, super::ProviderCategory::default()),
    };
    let compatibility_error = manifest
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|item| super::compatibility::validate(dir, item))
        .err();
    let (icon_path, icon_stamp, icon) = pack_icon_with_path(dir, manifest.as_ref().ok());
    let (wasm_origins, wasm_requires) = manifest
        .as_ref()
        .ok()
        .and_then(|item| super::wasm::manifest::read(dir, item).ok().flatten())
        .map(|options| (options.manifest.origins, options.manifest.requires))
        .unwrap_or_default();
    let entry = Arc::new(CachedPackDisk {
        pack_json_stamp,
        wasm_json_stamp,
        host_json_stamp,
        icon_path,
        icon_stamp,
        manifest,
        description,
        provider_category,
        compatibility_error,
        icon,
        wasm_origins,
        wasm_requires,
    });
    let mut guard = pack_disk_cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if guard.len() >= PACK_DISK_CACHE_CAP {
        guard.clear();
    }
    guard.insert(dir.to_path_buf(), Arc::clone(&entry));
    entry
}

fn is_wasm_from_disk(disk: &CachedPackDisk, entry: &str) -> bool {
    disk.manifest
        .as_ref()
        .map(super::wasm::manifest::is_wasm)
        .unwrap_or_else(|_| entry.ends_with(".wasm"))
}

pub(super) fn is_wasm_pack(dir: &Path, entry: &str) -> bool {
    is_wasm_from_disk(&cached_pack_disk(dir), entry)
}

pub(super) fn display_name(name: &str) -> &str {
    name.trim_end().rsplit_once('·')
        .filter(|(_, suffix)| suffix.trim().eq_ignore_ascii_case("wasm"))
        .map(|(label, _)| label.trim_end())
        .filter(|label| !label.is_empty())
        .unwrap_or(name)
}

/// 已安装包的摘要（界面列表用）。
///
/// 与 [`super::InstalledPack`] 的区别：这里是**给界面看的**，多带三样安装期才知道的
/// 事实（版本目录是否还在、入口是否存在、当前宿主是否在跑），少带注册表内部
/// 字段。界面据此把「装了但文件没了」画成异常行，而不是一个点了没反应的卡片。
///
/// `rename_all = "camelCase"`：这份结构体是**前端契约**（`plugins-page.tsx`
/// 逐字段读），而 `InstalledPack` 是磁盘格式（保持 snake_case 与既有注册表
/// 兼容）。两者刻意用两套命名，别为了「统一」把它们并成一个。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackSummary {
    /// 包 id。
    pub id: String,
    /// 显示名（清单里的 `name`；清单读不到时回落 id）。
    pub name: String,
    pub description: Option<String>,
    /// 版本。
    pub version: String,
    pub support_state: super::PackSupportState,
    pub required_version: Option<String>,
    pub update_required: bool,
    pub compatibility_error: Option<String>,
    pub unavailable_reason: Option<String>,
    /// 是否启用。
    pub enabled: bool,
    /// 是否已签名（安装时验签通过才为 true —— 界面据此显示「已签名 / 未签名」）。
    pub signed: bool,
    /// 安装时刻（毫秒）。
    pub installed_at: i64,
    /// 包声明的 provider（id / 展示名 / 是否启用）。
    pub providers: Vec<PackProviderSummary>,
    pub host: Option<serde_json::Value>,
    pub startup: Option<super::startup::LoadStatus>,
    pub provider_category: super::ProviderCategory,
    /// 入口二进制是否存在于磁盘（false = 包被外部删了 / 移动了）。
    pub entry_present: bool,
    /// 这个包声明的协议版本（与网关不一致时界面要提示升级）。
    pub protocol: u32,
    /// 包主页（可选）。
    pub homepage: Option<String>,
    /// 包图标（可选，`data:image/png;base64,…` 形态；没有则为 null）。
    ///
    /// ── 为什么内联成 data URI 而不是给一个 URL ─────────────────
    /// 图标在插件包的版本目录里（`plugins/<id>/<version>/assets/…`），不是
    /// `ui/` 下的静态资源 —— 静态服务只出 `ui_dir` 内的文件，为它开一条
    /// 能读任意插件目录的路由，等于把「装了个包」变成「能读磁盘」。内联进
    /// 列表响应既不用新增端点，也不扩大文件读取的边界。
    ///
    /// 体积上限见 [`ICON_MAX_BYTES`]：列表每次操作后都要重取，几 MB 的图
    /// 会让面板变卡。
    pub icon: Option<String>,
    /// 安装来源（official / community_wasm / custom_source / github_repo / local）。
    pub source: super::install::PackInstallSource,
    /// Wasm 沙箱声明的联网域名白名单。
    pub wasm_origins: Vec<String>,
    /// Wasm 沙箱声明的宿主能力列表。
    pub wasm_requires: Vec<String>,
    /// 这个包贡献的界面页面（空 = 纯后端包）。
    ///
    /// ── 客户端怎么用 ────────────────────────────────────────────
    /// 菜单项从这份清单动态生成：没装包就没有这些页面，卸载后页面自动消失
    /// （与「插件不在，这家就不存在」同一条原则，只是从 provider 级扩展到
    /// 页面级）。`url` 是网关托管的地址，客户端用 iframe 嵌。
    pub ui: Vec<PackUiSummary>,
}

/// 包内一个界面页面的摘要。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackUiSummary {
    pub id: String,
    pub title: String,
    pub icon: Option<String>,
    /// 网关托管地址（`/plugins/<pack>/ui/<entry>`）。
    pub url: String,
    /// 页面申报的默认归属分组（客户端内置分组 id，如 `g-overview`）。
    ///
    /// 网关**不解释**这个值：分组 id 是客户端的事实（桌面端与手机端各有自己
    /// 的默认布局），网关只负责把插件说的那句话原样转给客户端。校验与兜底
    /// 在客户端做（不认识就按第一组处理）。
    pub group: Option<String>,
    pub order: i32,
}

/// 包内一家 provider 的界面摘要。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackProviderSummary {
    pub id: String,
    pub label: String,
    /// 这一家是否启用（用户在界面上单独关掉某家）。
    pub enabled: bool,
    /// 这一家此刻是否真的装进了运行时注册表（宿主在跑且握手成功）。
    pub loaded: bool,
    /// 接管优先级来自安装记录，接管包停用或加载失败时仍保留。
    pub overridden_by: Option<String>,
}

/// 图标文件体积上限（2MB）。
///
/// 包里的图标是界面用的 44px 徽章，正常几十 KB。超过这个量级多半是把
/// 整张 4K 原图塞进了包 —— 内联进列表响应会让面板每次刷新都拖几百 KB
/// 到几 MB，所以宁可不显示图标（回落字母），也不把列表拖慢。
const ICON_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// 栅格图标超过此阈值且尺寸大于 [`ICON_MAX_EDGE`] 时在内存中缩放，避免把
/// 几百 KB 的 512px 原图反复内联进 JSON。
const ICON_SHRINK_THRESHOLD_BYTES: usize = 8 * 1024;
/// 面板图标最大渲染尺寸为 44px（2x 屏 88px），96px 兼顾清晰度与体积。
const ICON_MAX_EDGE: u32 = 96;

/// 将过大的栅格图标在内存中按比例缩放到不超过 [`ICON_MAX_EDGE`]，仅在体积变小时采用。
fn shrink_raster_icon(mime: &'static str, bytes: Vec<u8>) -> (&'static str, Vec<u8>) {
    if mime == "image/svg+xml" || bytes.len() <= ICON_SHRINK_THRESHOLD_BYTES {
        return (mime, bytes);
    }
    let Ok(image) = image::load_from_memory(&bytes) else {
        return (mime, bytes);
    };
    if image.width() <= ICON_MAX_EDGE && image.height() <= ICON_MAX_EDGE {
        return (mime, bytes);
    }
    let resized = image.resize(
        ICON_MAX_EDGE,
        ICON_MAX_EDGE,
        image::imageops::FilterType::Lanczos3,
    );
    let mut out = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut out);
    if resized.write_to(&mut cursor, image::ImageFormat::Png).is_ok()
        && !out.is_empty()
        && out.len() < bytes.len()
    {
        ("image/png", out)
    } else {
        (mime, bytes)
    }
}

/// 从版本目录里读出包图标，转成 data URI。
///
/// ── 找哪个文件 ──────────────────────────────────────────────
/// 清单的 `icons` 是一个**目录**（相对包根）。目录里放什么名字没有约定，
/// 所以按固定优先级挑第一个存在的：`logo.*` → `icon.*` → 目录下任意
/// 一张图。优先级而不是「第一个文件名」，是为了让作者能用 `logo.png`
/// 明确指定，而不是靠字典序碰运气。
///
/// 任何一步失败都返回 `None`（界面回落字母），不报错 —— 图标是装饰，
/// 不该让「列表」这个核心功能跟着失败。
fn pack_icon_with_path(
    dir: &Path,
    manifest: Option<&proto::PackManifest>,
) -> (Option<PathBuf>, Option<FileStamp>, Option<String>) {
    let Some(icons_dir) = manifest.and_then(|item| item.icons.as_ref()) else {
        return (None, None, None);
    };
    if icons_dir.starts_with(['/', '\\'])
        || icons_dir.contains(':')
        || icons_dir.split(['/', '\\']).any(|part| part == "..")
    {
        return (None, None, None);
    }
    let icons_dir = dir.join(icons_dir);
    let mut candidates: Vec<PathBuf> = Vec::new();
    for stem in ["logo", "icon"] {
        for ext in ["png", "webp", "jpg", "jpeg", "svg"] {
            candidates.push(icons_dir.join(format!("{stem}.{ext}")));
        }
    }
    // 上面都没命中时，取目录里任意一张图（排序保证同一份包每次选同一张）
    if let Ok(entries) = std::fs::read_dir(&icons_dir) {
        let mut rest: Vec<PathBuf> = entries
            .filter_map(|item| item.ok())
            .map(|item| item.path())
            .filter(|path| path.is_file() && is_image_path(path))
            .collect();
        rest.sort();
        candidates.extend(rest);
    }
    let Some(path) = candidates
        .into_iter()
        .find(|path| path.is_file())
        .and_then(|path| path.canonicalize().ok())
    else {
        return (None, None, None);
    };
    let Some(dir_canonical) = dir.canonicalize().ok() else {
        return (None, None, None);
    };
    if !path.starts_with(dir_canonical) {
        return (None, None, None);
    }
    let stamp = file_stamp(&path);
    let icon = icon_data_uri(&path, stamp);
    (Some(path), stamp, icon)
}

/// 一张图 → data URI；任何一步不成立都返回 `None`。
///
/// 与 [`pack_icon_with_path`] 共用同一套限制（体积上限、扩展名白名单），
/// 抽出来是因为聚合包要按 provider 逐张读图 —— 两处各写一遍迟早会漂。
fn icon_data_uri(path: &Path, stamp: Option<FileStamp>) -> Option<String> {
    if stamp.is_none_or(|meta| meta.len > ICON_MAX_BYTES) {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let mime = match path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "webp" => "image/webp",
        "jpg" | "jpeg" => "image/jpeg",
        "svg" => "image/svg+xml",
        _ => return None,
    };
    let (mime, bytes) = shrink_raster_icon(mime, bytes);
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Some(format!("data:{mime};base64,{encoded}"))
}

/// 聚合包里**某一家**的图标：`{icons 目录}/{provider-id}.{ext}`。
///
/// ── 为什么按 id 约定文件名 ──────────────────────────────────
/// 清单的 `icons` 是**一个目录**（协议里没有 per-provider 图标字段，加字段要
/// 动外部协议 crate）。一个聚合包带 20 多家，只有一张包图标没法给每家都配上。
/// 于是约定：目录下的 `<provider-id>.png|svg|webp|jpg` 就是那一家的图标。
///
/// 这条约定让「新增一家 provider」变成**纯插件侧改动** —— 往包里放一张
/// `<id>.png`、在 `pack.json` 的 `providers[]` 里加一条，主程序不用重编。
///
/// 找不到就返回 `None`，界面回落字母（与包图标同一口径，绝不报错）。
fn provider_icon(dir: &Path, icons_dir: &str, provider: &str) -> Option<String> {
    // provider id 会被拼进路径：只允许字母/数字/`-`/`_`，其余一律拒绝。
    // 这不是洁癖 —— `../` 能读到包目录外的任意文件，再内联进接口响应。
    if provider.is_empty()
        || provider.len() > 64
        || !provider
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    if icons_dir.starts_with(['/', '\\'])
        || icons_dir.contains(':')
        || icons_dir.split(['/', '\\']).any(|part| part == "..")
    {
        return None;
    }
    let icons_dir = dir.join(icons_dir);
    for ext in ["png", "svg", "webp", "jpg", "jpeg"] {
        let path = icons_dir.join(format!("{provider}.{ext}"));
        if !path.is_file() {
            continue;
        }
        let Ok(path) = path.canonicalize() else { continue };
        // 符号链接可能指到包外：确认最终路径仍在图标目录里
        let Ok(base) = dir.canonicalize() else { continue };
        if !path.starts_with(&base) {
            continue;
        }
        if let Some(icon) = icon_data_uri(&path, file_stamp(&path)) {
            return Some(icon);
        }
    }
    None
}

/// 扩展名是不是界面能显示的图片。
fn is_image_path(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "png" | "webp" | "jpg" | "jpeg" | "svg"
    )
}


/// 从已启用包的注册表缓存/清单查找提供商展示名，避免扫描图标与宿主状态。
pub(super) fn provider_label(id: &str) -> Option<String> {
    if crate::server::core::providers::availability::is_suspended(id) {
        return None;
    }
    let registry = PackRegistry::load();
    for pack in registry.packs {
        if !pack.enabled {
            continue;
        }
        let found = if !pack.manifest_providers.is_empty() {
            pack.manifest_providers
                .iter()
                .find(|item| item.id.as_str() == id)
                .map(|item| item.label.clone())
        } else {
            let dir = plugins_dir().join(&pack.id).join(&pack.version);
            cached_pack_disk(&dir).manifest.as_ref().ok().and_then(|manifest| {
                manifest
                    .providers
                    .iter()
                    .find(|item| item.id.as_str() == id)
                    .map(|item| item.label.clone())
            })
        };
        if let Some(label) = found {
            return Some(label);
        }
    }
    None
}

/// 列出全部已安装包（含未启用的）。
///
/// 清单读不出来不报错：`InstalledPack` 自己记着 `entry` 与版本，界面照样能
/// 显示一行「清单损坏，请重新安装」。整表读失败才返回空 —— 那是「没装过」。
pub fn list_packs() -> Vec<PackSummary> {
    let registry = PackRegistry::load();
    let scripts = super::script::runtime::display_owners();
    let owners = super::ownership::display_owners(&registry, &scripts);
    registry
        .packs
        .iter()
        .map(|pack| {
            let dir = plugins_dir().join(&pack.id).join(&pack.version);
            let disk = cached_pack_disk(&dir);
            let support_state = if super::support::NATIVE_PACKS_SUPPORTED || is_wasm_from_disk(&disk, &pack.entry) {
                super::PackSupportState::Supported
            } else {
                super::PackSupportState::LegacyUnsupported
            };
            let supported = support_state == super::PackSupportState::Supported;
            let compatibility_error = supported.then(|| disk.compatibility_error.clone()).flatten();
            let update_required = compatibility_error.is_some();
            let manifest = disk.manifest.as_ref().ok();
            let name = manifest
                .map(|item| display_name(&item.name).to_string())
                .unwrap_or_else(|| pack.id.clone());
            let description = disk.description.clone();
            let protocol = manifest.map(|item| item.protocol).unwrap_or(0);
            let homepage = manifest.and_then(|item| item.homepage.clone());
            let declared = manifest
                .map(|item| item.providers.clone())
                .unwrap_or_else(|| pack.manifest_providers.clone());
            let providers = declared
                .into_iter()
                .filter(|item| !crate::server::core::providers::availability::is_suspended(item.id.as_str()))
                .map(|item| {
                    let id = item.id.0.clone();
                    let enabled = pack.providers.get(&id).copied().unwrap_or(true);
                    let overridden_by = scripts.get(&id).or_else(|| owners.get(&id))
                        .filter(|owner| *owner != &pack.id).cloned();
                    PackProviderSummary {
                        loaded: supported && pack.enabled && enabled && overridden_by.is_none()
                            && super::startup::provider(&id).is_some_and(|state| state.available && state.pack_id == pack.id),
                        enabled,
                        overridden_by,
                        label: item.label,
                        id,
                    }
                })
                .collect();
            PackSummary {
                id: pack.id.clone(),
                name,
                description,
                version: pack.version.clone(),
                support_state,
                required_version: None,
                update_required,
                compatibility_error,
                unavailable_reason: super::ownership::unavailable_reason(pack),
                enabled: pack.enabled,
                signed: pack.signed,
                installed_at: pack.installed_at,
                providers,
                host: super::host_for_pack(&pack.id).map(|host| {
                    let status = host.status();
                    serde_json::json!({
                        "running": status.running, "ready": status.ready, "providers": status.providers,
                        "crashes": status.crashes, "disabled": status.disabled,
                        "lastError": status.last_error,
                    })
                }),
                startup: super::startup::status(&pack.id),
                provider_category: disk.provider_category,
                entry_present: dir.join(&pack.entry).exists(),
                protocol,
                homepage,
                icon: disk.icon.clone(),
                source: pack.effective_source(),
                wasm_origins: disk.wasm_origins.clone(),
                wasm_requires: disk.wasm_requires.clone(),
                ui: Vec::new(),
            }
        })
        .collect()
}

/// 当前归属包的提供商图标；Wasm 单提供商包与插件卡片共用同一张图。
///
/// ── 聚合包也能逐家给图（2026-12-03）──────────────────────────
/// 原来这里要求包**只声明一个** provider，否则整包跳过 —— 结果本 fork 这种
/// 「一个包 22 家」的形态只能靠主程序内置表，加一家就要重编主程序、重出安装包。
///
/// 现在改成两级：
///   1. 单 provider 的 Wasm 包 → 仍用包图标（历史行为不变）；
///   2. 任意包 → 按 `<icons 目录>/<provider-id>.png|svg…` 逐家找（见
///      [`provider_icon`]）。
///
/// 于是「加一家 provider + 配一张图」变成纯插件侧改动。
pub fn provider_icons() -> serde_json::Value {
    let registry = PackRegistry::load();
    let scripts = super::script::runtime::display_owners();
    let owners = super::ownership::display_owners(&registry, &scripts);
    let mut icons = super::script::provider_icons().as_object().cloned().unwrap_or_default();
    for pack in registry.packs.iter().filter(|pack| super::support::installed_state(pack) == super::PackSupportState::Supported) {
        let dir = plugins_dir().join(&pack.id).join(&pack.version);
        let disk = cached_pack_disk(&dir);
        let Ok(manifest) = disk.manifest.as_ref() else { continue };
        if manifest.id != pack.id {
            continue;
        }
        let icons_dir = manifest.icons.as_deref();

        // ── 1. 单 provider 的 Wasm 包：整包一张图（原有行为）──
        if let [provider] = pack.manifest_providers.as_slice() {
            let id = provider.id.as_str();
            if !scripts.contains_key(id) && owners.get(id).is_none_or(|owner| owner == &pack.id) {
                // 已安装的 Wasm 包保留提供商归属，缺图不能借用被覆盖的脚本插件图标。
                // 注意 remove 必须在 wasm 判定**之前**：非 wasm 的单 provider 包
                // 同样不能借用脚本插件的图（这是原有语义，别挪进下面的 if）。
                icons.remove(id);
                if super::wasm::manifest::is_wasm(manifest)
                    && manifest.providers.len() == 1
                    && manifest.providers[0].id.as_str() == id
                {
                    if let Some(icon) = disk.icon.clone() {
                        icons.insert(id.to_string(), serde_json::Value::String(icon));
                    }
                }
            }
        }

        // ── 2. 逐家图标：`<icons 目录>/<provider-id>.*` ──
        // 对**任意**包生效（含聚合包）。已被脚本插件接管的家不覆盖。
        let Some(icons_dir) = icons_dir else { continue };
        for provider in &manifest.providers {
            let id = provider.id.as_str();
            if scripts.contains_key(id) || owners.get(id).is_some_and(|owner| owner != &pack.id) {
                continue;
            }
            // 单 provider 包已经用包图标兜过底了，这里只在它缺图时补
            if icons.contains_key(id) {
                continue;
            }
            if let Some(icon) = provider_icon(&dir, icons_dir, id) {
                icons.insert(id.to_string(), serde_json::Value::String(icon));
            }
        }
    }
    serde_json::Value::Object(icons)
}

/// 当前归属包的提供商图标及内容版本哈希；供 `/api/session` 与 `/api/accounts?view=index`
/// 做条件跳过，避免客户端每次刷新都重下全部插件图标。
pub fn provider_icons_with_rev() -> (serde_json::Value, String) {
    let icons = provider_icons();
    let mut hasher = Sha256::new();
    if let Some(map) = icons.as_object() {
        let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
        keys.sort_unstable();
        for key in keys {
            hasher.update(key.as_bytes());
            hasher.update([0u8]);
            if let Some(value) = map.get(key).and_then(serde_json::Value::as_str) {
                hasher.update(value.as_bytes());
            }
            hasher.update([0xffu8]);
        }
    }
    let digest = hasher.finalize();
    let mut rev = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut rev, "{byte:02x}");
    }
    (icons, rev)
}

// ─── UI 资源托管 ─────────────────────────────────────────────

/// 旧插件网页不再托管；WASM 只使用主程序的声明式界面。
pub fn resolve_ui_file(_pack_id: &str, _rest: &str) -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod icon_tests {
    use super::*;
    use std::fs;

    /// 建一个临时包目录：`assets/` 下放指定的文件。
    fn fixture(tag: &str, files: &[(&str, &[u8])]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("a2a-icon-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("assets")).ok();
        for (name, bytes) in files {
            fs::write(root.join("assets").join(name), bytes).ok();
        }
        root
    }

    // 1×1 透明 PNG，字节数足够小、扩展名对得上，走的是真实解码路径之外的分支
    const PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89,
    ];

    /// 聚合包按 id 取图：这正是本 fork 需要的形态（一个包 22 家）。
    #[test]
    fn provider_icon_reads_by_id() {
        // 两张图内容**必须不同** —— 否则「不能串」这条断言是假的：
        // 同一份字节 base64 后必然相等（第一版就栽在这，用例自己写错了）。
        let mut other = PNG.to_vec();
        other.push(0x00);
        let dir = fixture(
            "byid",
            &[("dumate.png", PNG), ("quwork.png", &other)],
        );
        let icon = provider_icon(&dir, "assets", "dumate").expect("应读到 dumate 的图");
        assert!(icon.starts_with("data:image/png;base64,"), "应是 PNG data URI");
        let other_icon = provider_icon(&dir, "assets", "quwork").expect("应读到 quwork 的图");
        assert_ne!(icon, other_icon, "两家各自的图不能被串");
        fs::remove_dir_all(&dir).ok();
    }

    /// 没配图的家返回 None（界面回落字母），不是报错。
    #[test]
    fn provider_icon_missing_returns_none() {
        let dir = fixture("missing", &[("dumate.png", PNG)]);
        assert!(provider_icon(&dir, "assets", "nobody").is_none());
        fs::remove_dir_all(&dir).ok();
    }

    /// 路径穿越必须被挡住 —— 这一条是安全边界，不是风格问题。
    #[test]
    fn provider_icon_rejects_traversal() {
        let dir = fixture("traversal", &[("dumate.png", PNG)]);
        for evil in ["../pack", "..", "a/b", "a\\b", "", "x y", "a.b"] {
            assert!(
                provider_icon(&dir, "assets", evil).is_none(),
                "provider id {evil:?} 不该被接受"
            );
        }
        // icons 目录本身也不许指到包外
        assert!(provider_icon(&dir, "../assets", "dumate").is_none());
        assert!(provider_icon(&dir, "/etc", "dumate").is_none());
        fs::remove_dir_all(&dir).ok();
    }

    /// 多种扩展名都能命中，且 PNG 优先于 SVG（同一家只该有一张图，
    /// 顺序固定才不会因为文件系统枚举顺序换来换去）。
    #[test]
    fn provider_icon_prefers_png_over_svg() {
        let dir = fixture(
            "ext",
            &[("dumate.svg", b"<svg xmlns='http://www.w3.org/2000/svg'/>"), ("dumate.png", PNG)],
        );
        let icon = provider_icon(&dir, "assets", "dumate").expect("应命中");
        assert!(icon.starts_with("data:image/png;base64,"), "PNG 应优先");
        fs::remove_dir_all(&dir).ok();
    }

    /// 没有 icons 目录时安静返回 None，不影响其它家。
    #[test]
    fn provider_icon_without_icons_dir() {
        let dir = fixture("nodir", &[]);
        assert!(provider_icon(&dir, "absent", "dumate").is_none());
        fs::remove_dir_all(&dir).ok();
    }
}
