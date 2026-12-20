#!/usr/bin/env bash
# 上游补丁重放核对 —— 与《上游改动重放清单.md》§5 一一对应。
#
# 用法（任意目录下均可）：
#   bash scripts/replay-check.sh                      # 主包树=脚本上级，自动找插件树
#   bash scripts/replay-check.sh <含 provider-plugins 的目录>  # 只换插件树
#   bash scripts/replay-check.sh <主包树> <插件树>      # 两个都指定（合并试算时用）
#
# 为什么要找插件树：主包在 `main-patched`、插件在 `plugin` 分支，
# 两者不在同一个工作树里。插件侧锚点必须去插件的 checkout 里查。
#   默认顺序：./provider-plugins（在 plugin 分支时可用）
#            → .workbuddy/tmp/wt2/provider-plugins（插件 worktree）
#
# 关键：两个路径都先绝对化再 cd，否则传 `.` / `..` 会被解析到脚本的 $MAIN 上，
#       产生一堆「无此文件」的假 MISS（历史上踩过一次，41 项假缺失）。
#
# 退出码 0 = 全部锚点在；非 0 = 有缺失，逐条打印 MISS。
# 说明：这里查的是「本地补丁是否还在」，不是「代码是否正确」。
#       编译验证只能靠 CI（本机没有 Rust 工具链）。
#
# ── 为什么放在 scripts/ 而不是 .workbuddy/ ────────────────────
# `.gitignore` 里 `.workbuddy/*` 只放行 `*.md`，脚本躺在那儿等于**没有闸门**：
# 换台机器、或者从 clone 重放，这个核对根本不存在，而文档还在让你 `bash` 它。
# 机制层的东西必须跟仓库走（见 AGENTS.md「写脚本必须进仓库」）。

set -uo pipefail
SELF_DIR="$(cd "$(dirname "$0")" && pwd)"
MAIN="$(cd "$SELF_DIR/.." && pwd)"

# ── 定位主包树 / 插件树 ──────────────────────────────────────
if [ $# -ge 2 ] && [ -d "$1" ]; then
  MAIN="$(cd "$1" && pwd)"
  PLUG="$(cd "$2" && pwd)"
elif [ $# -ge 1 ] && [ -d "$1" ]; then
  PLUG="$(cd "$1" && pwd)"
elif [ -d "$MAIN/provider-plugins" ]; then
  PLUG="$MAIN"
elif [ -d "$MAIN/.workbuddy/tmp/wt2/provider-plugins" ]; then
  PLUG="$MAIN/.workbuddy/tmp/wt2"
else
  echo "找不到插件树：请先 git worktree add .workbuddy/tmp/wt2 plugin"
  echo "或传参：bash .workbuddy/重放核对.sh <含 provider-plugins 的目录>"
  exit 2
fi
cd "$MAIN" || exit 2
echo "主包树：$MAIN"
echo "插件树：$PLUG"
echo

ok=0; miss=0
hit() {  # hit <相对插件树的路径或从主包根起的绝对相对路径>, <关键字>
  local f="$1" needle="$2"
  [ -f "$f" ] || { miss=$((miss+1)); printf 'MISS(无此文件)  %s\n' "$f"; return; }
  if grep -q -- "$needle" "$f" 2>/dev/null; then ok=$((ok+1));
  else miss=$((miss+1)); printf 'MISS  %s  ::  %s\n' "$f" "$needle"; fi
}
absent() {
  local f="$1" needle="$2"
  if grep -q -- "$needle" "$f" 2>/dev/null; then
    miss=$((miss+1)); printf 'SHOULD-BE-GONE  %s  ::  %s\n' "$f" "$needle"
  else ok=$((ok+1)); fi
}

echo "── 插件 · CodeArts ──────────────────────────────────────"
P="$PLUG/provider-plugins/crates/providers/src/providers"
hit "$P/codearts/credentials.rs" "SESSION_COOKIE_FIELD"
hit "$P/codearts/credentials.rs" "SSO_TGC_FIELD"
hit "$P/codearts/credentials.rs" "SSO_TGC_PUSHED_FIELD"
hit "$P/codearts/credentials.rs" "SESSION_WINDOW_FIELD"
hit "$P/codearts/balance.rs"     "usage_document_full"
hit "$P/codearts/credits.rs"     "CREDIT_PAGE_PATH"
hit "$P/codearts/credits.rs"     "OPS_CAMPAIGN_PATH"
hit "$P/codearts/session_window.rs" "LOGIN_POLICY_PATH"
hit "$P/codearts/session_window.rs" "WANTED_SESSION_TIMEOUT_MINUTES"
hit "$P/codearts/stream_fault.rs" "looks_like_refusal"
hit "$P/codearts/adapter.rs"     "credit_expiry: true"
hit "$P/codearts/adapter.rs"     "credit_detail: true"
hit "$P/codearts/mod.rs"         "pub(crate) mod session_window;"
hit "$P/codearts/oauth.rs"       "sso_tgc: String::new()"
hit "$P/codearts/redact.rs"      "credential.sso_tgc"

echo "── 插件 · 豆包 ──────────────────────────────────────────"
hit "$P/doubaowork/mod.rs"      "mod webview;"
hit "$P/doubaowork/mod.rs"      "mod sign;"
hit "$P/doubaowork/api.rs"      "query_pairs"
hit "$P/doubaowork/api.rs"      "pairs_to_wire"
hit "$P/doubaowork/rewards.rs"  "CHECKIN_BLOCKED"
hit "$P/doubaowork/accounts.rs" "cookie_pairs"
hit "$P/doubaowork/webview.rs"  "signed_in"
# 反向判据：上游那两个模块不能回来（会与 rewards.rs 抢签到）
absent "$P/doubaowork/mod.rs" "mod checkin;"
absent "$P/doubaowork/mod.rs" "mod checkin_state;"
# 反向判据：checkin_with_options 只能定义一次（合并出两份是历史事故）
n=$(grep -c "fn checkin_with_options" "$P/doubaowork/mod.rs" 2>/dev/null || echo 0)
if [ "$n" = "1" ]; then ok=$((ok+1)); else miss=$((miss+1)); printf 'DUP  %s  :: fn checkin_with_options 出现 %s 次（应为 1）\n' "$P/doubaowork/mod.rs" "$n"; fi

echo "── 插件 · Qoder / 小浣熊 / 其他 ─────────────────────────"
hit "$P/qoder/checkin.rs"     "daily_window_start"
hit "$P/qoder/credentials.rs" "normalize_cookie"
hit "$P/qoder/credentials.rs" "session_cookie_of"
hit "$P/qoder/refresh.rs"     "fresh.session_cookie"
hit "$P/qoder/mod.rs"         "is_qwenwork()"
hit "$P/qoder/balance.rs"     "web_credit_packs"
hit "$P/raccoon/balance.rs"   "income_bills"
hit "$P/raccoon/mod.rs"       "session_id_for"
hit "$P/trae/checkin.rs"      "checkin_device_id"
hit "$P/trae/checkin.rs"      "claims_already_checked_in"
hit "$P/autoclaw/balance.rs"  "ledger_batches"
# 百度搭子签到版本闸门（2026-12-20，修改清单 §210）：缺版本头或 client-type=web → 410105
hit "$P/dumate/accounts.rs"   "CLIENT_VERSION"
hit "$P/dumate/accounts.rs"   "X-Dumate-Client-Type"
# officeace：本地旧版把「HTTP 200/403 但业务拒绝」写在 subscription.rs 的 business_error()；
# 上游 v3.5.0-beta.1 抽出 upstream.rs 的 response_error() 统一处理（含 APIG.* 过期判定），
# 已覆盖本地语义 → 判据改指上游实现，不再要求 business_error 存在。
hit "$P/officeace/upstream.rs" "fn response_error"
hit "$P/officeace/upstream.rs" "CONTROL_TOKEN_EXPIRED"
hit "$PLUG/provider-plugins/crates/provider-sdk/src/timeouts.rs" "BACKSTOP_MARGIN_MS"

echo "── 插件 · 注册 / 清单 ───────────────────────────────────"
hit "$P/mod.rs" '"minimax"'
hit "$P/mod.rs" "pub mod minimax;"
hit "$PLUG/provider-plugins/crates/providers/Cargo.toml" '"minimax"'
hit "$PLUG/provider-plugins/pack.json" '"minimax"'
hit "$PLUG/provider-plugins/pack.json" '"label": "minimax-cn"'

echo "── 主包 · 后端 ──────────────────────────────────────────"
S=desktop-tauri/src-tauri/server/src/server
hit "$S/core/routing.rs"            "credit_rank"
hit "$S/config/types.rs"            "ROUTING_STRATEGY_CREDIT"
hit "$S/core/account_order.rs"      "credit_expiries_at"
hit "$S/core/prompt.rs"             "QINGDAO_RULE"
hit "$S/core/plugin_host/rpc.rs"    "is_content_block_code"
hit "$S/core/account_store/codearts_accounts.rs" "looks_like_tgc"
hit "$S/core/account_store/qoder_accounts.rs"    "normalize_session_cookie"
hit "$S/core/account_store/mod.rs"  "supports_session_cookie"
hit "$S/api/accounts.rs"            "codearts_accounts"
hit "$S/core/cloud_sync/webdav.rs"  "JGY_QUOTA_403"
hit "desktop-tauri/src-tauri/src/codearts_login.rs" "looks_like_tgc"
hit "desktop-tauri/src-tauri/src/login.rs"          "capture_codearts_tgc"
# 探测缓存层（fork 自加，上游是「每次现探测」；指纹逻辑必须一起带）
hit "$S/core/agents/paths.rs"            "DETECT_TTL"
hit "$S/core/agents/paths.rs"            "DETECT_ENV_KEYS"
hit "$S/core/agents/paths.rs"            "env_fingerprint"

echo "── 主包 · 前端 ──────────────────────────────────────────"
hit "desktop-tauri/ui-islands/src/islands/accounts-panels.tsx" "CreditExpiryCell"
hit "desktop-tauri/ui-islands/src/islands/accounts-features.ts" "credit_expiry"
hit "desktop-tauri/ui-islands/src/islands/accounts-settings-dialog.tsx" "looksLikeTgc"
hit "desktop-tauri/ui-shared/usage-readings.ts" "creditExpiryBatchOf"
hit "desktop-tauri/mobile/src/lib/providerFacts.ts" "creditExpiryBatchOf"
hit "desktop-tauri/i18n/i18n-src/en/account-settings.json" "SSO 票根"
hit "desktop-tauri/i18n/i18n-src/en/accounts.json" "最先到期的积分批次"

# ── 主包 · 记忆中枢（自研模块，清单 §3.7）─────────────────────
# 上游完全没有这块，所以它不会出现在 `git diff <旧tag> <新tag>` 里。
# 这 18 条是「整块搬运 + 20 个挂载点」的最小判据：文件在、挂载点也在。
# 只查文件存在是不够的 —— 文件拷过来但 core/mod.rs 少一行 `pub mod memory;`
# 就编译不过；少一行路由就整页 404。两类都要查。
echo
echo "── 主包 · 记忆中枢（§3.7，自研模块）────────────────────"
MS="desktop-tauri/src-tauri/server/src/server"
hit "$MS/core/memory/mod.rs"        "PROFILE_SUBS"
hit "$MS/core/memory/store.rs"      "pub fn trash_root"
hit "$MS/core/memory/index.rs"      "unicode61"
hit "$MS/core/memory/sync.rs"       "pub fn summary"
hit "$MS/core/memory/enrich.rs"     "PROFILE_PIN_TAG"
hit "$MS/core/memory/schedule.rs"   "run_profile_now"
hit "$MS/core/tool_services/memory_mcp.rs" "MEMORY_VERSION"
hit "$MS/api/memory.rs"             "post_profile_pin"
# 挂载点：这 10 条漏任何一条都是「功能静默缺失」
hit "$MS/core/mod.rs"               "pub mod memory;"
hit "$MS/api/mod.rs"                "pub mod memory;"
hit "$MS/mod.rs"                    "core::memory::schedule::spawn()"
hit "$MS/http.rs"                   "/api/memory/config"
hit "$MS/http.rs"                   "/mcp/memory"
hit "$MS/http.rs"                   'route("/mcp"'   # 只填 origin 的客户端（豆包，§118）
hit "$MS/http.rs"                   "x-agent"
hit "$MS/api/tool_runtime.rs"       "mcp_memory"
hit "$MS/core/crypto.rs"            "MemorySync"
hit "$MS/core/tool_services/mod.rs" "MEMORY_SERVICE_ID"
hit "$MS/core/tool_services/mcp.rs" "McpServerKind::Memory"
hit "$MS/core/tool_services/install.rs" 'X-Agent'
# 前端：三处页面数组必须同时在（少一个 = 点了没反应）
hit "desktop-tauri/ui-islands/src/desktop-shell.tsx" "'memory'"
hit "desktop-tauri/ui/app.js"                       "memory: wbI18n.t('记忆中枢')"
hit "desktop-tauri/ui/sidebar-layout.js"            "key: 'memory'"
hit "desktop-tauri/ui/icons.js"                     "memory: '<g fill="
hit "desktop-tauri/ui/index.html"                   "css/page-memory.css"
hit "desktop-tauri/ui/css/page-memory.css"          "mm-prof-tabs"
hit "desktop-tauri/i18n/i18n-src/en/common.json"    "记忆中枢"
# 页面岛登记（§200）：v3.7.1 把 v3.6.10 的 `import.meta.glob('./islands/*.tsx')`
# 自动引入换成了 17 项显式 `registerPageLoader` 白名单。fork 自研三页不在白名单里
# → 它们的 .tsx 从未被任何模块 import → 构建后没有 chunk → 切页一片空白（无报错）。三条都不能少。
hit "desktop-tauri/ui-islands/src/island-registry.ts" "registerPageLoader('memory'"
hit "desktop-tauri/ui-islands/src/island-registry.ts" "registerPageLoader('skills-hub'"
hit "desktop-tauri/ui-islands/src/island-registry.ts" "registerPageLoader('webdav-sync'"
# 导入来源（§119）：Trae 必须同时有「加密库」与「原生记忆」两条。
# 只留加密库那条，卡片照样有、页面照样开 —— 点「导入该来源」扫的是 SQLCipher
# 主库，解不开 → 0 条，症状是「点了没反应」。不报错的静默缺失。
hit "$MS/core/memory/import_registry.rs"            'id: "trae-memory"'
# 同一条毛病的交互侧：读法不支持的来源不许让点（否则又回到「点了没反应」）。
hit "desktop-tauri/ui-islands/src/islands/memory-tab-import.tsx" "row.kind === 'md'"
# 正向判据（3 条）：请求级注入在 2026-11-21 已恢复（cb56a6ba），**必须存在**。
# ⚠ 这里原先是两条 absent（「初版转发前注入必须不存在」）—— 那是 2026-11-16 删注入
#   层时的口径。11-21 注入层以「按线索命中」的第二版重建后这两条就永久红了，
#   而文档 §5.1 早已改成正向判据、脚本没跟。凡是「反向判据」都要写清它对应的
#   时间点，否则删掉的功能一旦回来，判据会把正确状态报成缺失。
hit "$MS/core/memory/mod.rs"        "pub mod inject;"
hit "$MS/api/chat.rs"               "inject::inject_chat"
hit "$MS/core/memory/config.rs"     "inject.profileTokens"

# ── 主包 · 订阅与内置内核（清单 §120，上游 3.3.0-beta.6 删掉后装回）──────
# 整套模块不在 `git diff <旧tag> <新tag>` 里（上游树里没有），漏重放不会编译失败，
# 只会运行时静默缺功能。文件在 + 挂载点也在才算重放完成。
echo
echo "── 主包 · 订阅与内置内核（§120，上游删掉后装回）────────────"
hit "$MS/core/mod.rs"               "pub mod sub_kernel;"
hit "$MS/api/mod.rs"                "pub mod subscriptions;"
hit "$MS/http.rs"                   "/api/subscriptions"
hit "$MS/core/proxy_pool.rs"        "find_subscription_node"
hit "$MS/core/proxy_pool.rs"        "sync_subscription_nodes"
# 停机锚点实际在桌面壳的 lifecycle/stopping.rs，不是 server/shutdown.rs（2026-12-04 核过）
hit "desktop-tauri/src-tauri/src/backend/lifecycle/stopping.rs" "crate::server::core::sub_kernel::shutdown();"
hit "desktop-tauri/ui-islands/src/islands/proxies-page.tsx" "isPortlessSubscription"

# ── 主包 · 代理池版式 + 双客户端探测（清单 §121）─────────────────────
# 上游 `9d2b0b38` 把 CLASH_APP_ID 从 Verge 换成 EasyClash；本地改回 Verge 优先、
# EasyClash 兜底，并把客户端名从写死改成 provider_label()。E0063 闸门也要在仓库里，
# 否则新增字段后测试构造漏写只有 CI 抓得到（§121 CI 首轮三平台全红就是这么来的）。
echo
echo "── 主包 · 代理池版式 + 双客户端探测（§121）──────────────────"
hit "$MS/core/clash.rs"             "VERGE_APP_ID"
hit "$MS/core/clash.rs"             "EASYCLASH_APP_ID"
hit "$MS/core/clash.rs"             "read_active_config"
hit "$MS/core/clash.rs"             "provider_label"
hit "$MS/core/proxies.rs"           "provider_label()"
hit "$MS/core/update/client.rs"     "provider_label()"
hit "desktop-tauri/ui-shared/clash-proxy.ts" "rememberClashProvider"
hit "desktop-tauri/ui-islands/src/islands/proxies-page.tsx" "proxyGroups"
hit "desktop-tauri/ui-islands/src/islands/proxies-state.ts" "rememberClashProvider"
hit "scripts/precheck-rust.mjs"     "E0063"

echo
printf '通过 %d 项，缺失 %d 项\n' "$ok" "$miss"
[ "$miss" -eq 0 ] || { echo "→ 有锚点缺失：重放未完成，或上游已吸收该改动（见清单 §0 第 3 步）"; exit 1; }
echo "→ 锚点齐全。注意这只证明「本地补丁在」，编译仍需 CI。"
