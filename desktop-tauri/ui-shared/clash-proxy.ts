/**
 * 代理客户端快照（后端 `core/clash.rs` 的 `ClashSnapshot` 前端形状）。
 *
 * 后端 2026-12-04 起按「Clash Verge 优先、EasyClash 兜底」探测：
 * `%APPDATA%\io.github.clash-verge-rev.clash-verge-rev\verge.yaml` 存在就用 Verge，
 * 否则回落 `com.easyclash.desktop\store.json`。前端因此**不能写死客户端名**，
 * 一律读 `providerLabel`（Clash Verge / EasyClash），`provider` 拿稳定键做判断。
 */
export type ClashProvider = 'clash-verge' | 'easyclash'

export type ClashProxySnapshot = {
  available?: boolean
  /** 实际用到的客户端；`available:false` 时为 null */
  provider?: ClashProvider | null
  /** 客户端的显示名（Clash Verge / EasyClash）；不可用时后端给「客户端」 */
  providerLabel?: string
  error?: string | null
  dir?: string | null
  options?: Array<{
    uid?: string
    name?: string
    port?: number
    kind?: 'mixed' | 'listener'
    enabled?: boolean
    profileActive?: boolean
  }>
}

/**
 * 进程级记住最近一次读到的客户端名。
 *
 * 为什么需要它：`poolItemLabel` 这类纯函数在账号页 / 更新设置 / 模型测试弹窗里
 * 被调用，那些地方手里只有一条池条目、没有快照。逐处传 `provider` 要改五六个
 * 调用点，漏一个就仍然念错牌子；改为「快照读到时记一笔、念名字时读它」，
 * 调用方零改动，口径也仍然只有一个来源（后端 `providerLabel`）。
 */
let lastProviderLabel = ''

/** 收到代理池 / 代理列表响应时调用（`proxies-state.accept` 里那一条） */
export function rememberClashProvider(snapshot?: ClashProxySnapshot | null): void {
  const label = snapshot?.providerLabel
  if (label && label.trim()) lastProviderLabel = label.trim()
}

/** 快照的客户端显示名。传参优先，其次用记住的那个；都没有时回落通名。 */
export function clashProviderLabel(snapshot?: ClashProxySnapshot | null): string {
  const label = snapshot?.providerLabel
  if (label && label.trim()) return label.trim()
  return lastProviderLabel || '代理客户端'
}
