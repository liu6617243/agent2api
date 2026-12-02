use agent2api_provider_protocol as proto;
use serde::Serialize;

use super::install::{self, InstalledPack};

pub(super) const LEGACY_REASON: &str = "旧原生提供商插件已停止支持，请安装对应的 WASM 插件；已有账号和配置保留。";

/// 本 fork 是否保留**原生（非 WASM）插件包**的支持。
///
/// ── 为什么与上游分叉 ────────────────────────────────────────
/// 上游 v3.6.2 起把原生插件判为「停止支持」，只认按家拆分的 WASM 包
/// （见 `LEGACY_REASON` 与 `require_wasm`）。本 fork 的产品形态是
/// **主程序 exe + 原生插件单 exe**，这不是习惯问题：
///
///   · 相当一部分 provider 要做**本机凭证读取**（浏览器 cookie、本机配置文件、
///     桌面端 token），WASM 沙箱里拿不到这些；
///   · 还有进程级动作（拉起本机 CLI / 访达窗口），沙箱里同样做不到；
///   · 36 家 provider 拆成 36 个 wasm 包，安装与更新成本也高得多。
///
/// 所以这里把原生通道**保留**下来。上游的代码路径并没有删（`lifecycle.rs`
/// 里 `Command::new(&self.options.exe)` 那段仍在，原生与 script 共用），
/// 只是前面多了三道闸。这个常量就是那三道闸的开关。
///
/// ⚠ **与上游的分叉点（合并上游时必须逐处复核）**：
///   1. `support::require_wasm`      —— 装包校验
///   2. `support::installed_state`   —— 包状态（Supported / LegacyUnsupported）
///   3. `Host::ensure`               —— 启动前的形态闸
///   4. `Host::start`                —— 真正 spawn 前的形态闸
///   5. `pack_view::list_packs`      —— 插件页展示用的包状态
pub(super) const NATIVE_PACKS_SUPPORTED: bool = true;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PackSupportState {
    Supported,
    LegacyUnsupported,
}

pub(super) fn require_wasm(manifest: &proto::PackManifest) -> Result<(), String> {
    if NATIVE_PACKS_SUPPORTED {
        return Ok(());
    }
    if super::wasm::manifest::is_wasm(manifest) {
        Ok(())
    } else {
        Err(LEGACY_REASON.to_string())
    }
}

pub(crate) fn installed_state(pack: &InstalledPack) -> PackSupportState {
    if NATIVE_PACKS_SUPPORTED {
        return PackSupportState::Supported;
    }
    let dir = install::plugins_dir().join(&pack.id).join(&pack.version);
    if super::pack_view::is_wasm_pack(&dir, &pack.entry) {
        PackSupportState::Supported
    } else {
        PackSupportState::LegacyUnsupported
    }
}

pub(super) fn legacy_reason(pack: &InstalledPack) -> Option<String> {
    (installed_state(pack) == PackSupportState::LegacyUnsupported)
        .then(|| LEGACY_REASON.to_string())
}
